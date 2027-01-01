//! How a saved command is set up, on the cards a bot's page has: for its own
//! page, and for the review of one an agent asked to save or change.

use super::*;
use crate::{
    automation_ui::{AUTO, Fact, facts_card},
    launch_form::{DEFAULT, effort_label},
};

/// A command as it would be saved, each row with what it was where a change
/// replaces that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandReview {
    setup: Vec<Fact>,
    /// The agents it can run on beyond a lone one, which is among `setup`.
    choices: Vec<(String, Vec<Fact>)>,
    /// Something was written out, which the review then says.
    pub revealed: bool,
}

impl CommandReview {
    /// `definition` beneath a title that calls the command `titled`, and what
    /// it replaces if that is a change to `former`.
    pub fn new(
        titled: &str,
        definition: &Definition,
        former: Option<&Definition>,
        accounts: &[AccountChoice],
        models: &Models,
    ) -> Self {
        let mut named = Vec::with_capacity(2);
        // The title over these has its name, so only another one is a row,
        // whether or not what it replaces could be read.
        let renamed = former.is_some_and(|former| former.name != definition.name);
        if renamed || titled != definition.name {
            let was = former.map(|former| former.name.as_str());
            named.push(replacing("Name", &definition.name, was, renamed));
        }
        let described = former.is_some_and(|former| former.description != definition.description);
        if described || !definition.description.is_empty() {
            let said = |definition: &Definition| match definition.description.as_str() {
                "" => "None".to_owned(),
                description => description.to_owned(),
            };
            let was = former.map(said);
            named.push(
                replacing("Description", said(definition), was.as_deref(), described).written(),
            );
        }
        let mut review = Self::setup(definition, former, accounts, models);
        review.setup.splice(0..0, named);
        let facts = review
            .setup
            .iter_mut()
            .chain(review.choices.iter_mut().flat_map(|(_, facts)| facts));
        for fact in facts {
            review.revealed |= fact.write_out();
        }
        review
    }

    /// All but what a page says of it in its heading.
    pub(super) fn setup(
        definition: &Definition,
        former: Option<&Definition>,
        accounts: &[AccountChoice],
        models: &Models,
    ) -> Self {
        let mut setup = Vec::with_capacity(8);
        // Values that read alike can still differ, as two accounts this window
        // doesn't list do, so the settings themselves are compared.
        let mut row = |name, say: &dyn Fn(&Definition) -> String, changed: bool| {
            let was = former.map(say);
            setup.push(replacing(name, say(definition), was.as_deref(), changed));
        };
        row(
            "Runs on",
            &|definition| accepts_label(definition.accepts).to_owned(),
            former.is_some_and(|former| former.accepts != definition.accepts),
        );
        // What a command doesn't ask for goes unsaid, unless it did.
        let asks = former.is_some_and(|former| former.input_label != definition.input_label);
        if asks || definition.input_label.is_some() {
            row(
                "Asks for",
                &|definition| {
                    let label = definition.input_label.clone();
                    label.unwrap_or_else(|| "Nothing".to_owned())
                },
                asks,
            );
        }
        row(
            "How it runs",
            &|definition| session_label(definition.session).to_owned(),
            former.is_some_and(|former| former.session != definition.session),
        );
        let moved = former.is_some_and(|former| former.accounts != definition.accounts);
        row(
            "Accounts",
            &|definition| accounts_label(&definition.accounts, accounts),
            moved,
        );
        if definition.accounts == Accounts::Auto
            && !moved
            && let Some(auto) = setup.last_mut()
        {
            auto.explain("Each run uses whichever allowed account has the most usage to spare.");
        }

        let was = former.map_or(&[][..], |former| &former.variants);
        let mut choices = Vec::new();
        if let ([variant], [] | [_]) = (&definition.variants[..], was) {
            setup.extend(variant_facts(variant, was.first(), models));
        } else {
            for (index, variant) in definition.variants.iter().enumerate() {
                let new = if former.is_some() && index >= was.len() {
                    " (new)"
                } else {
                    ""
                };
                choices.push((
                    format!("{}{new}", place(index)),
                    variant_facts(variant, was.get(index), models),
                ));
            }
            for (index, variant) in was.iter().enumerate().skip(definition.variants.len()) {
                choices.push((
                    format!("{} (removed)", place(index)),
                    variant_facts(variant, None, models),
                ));
            }
        }
        Self {
            setup,
            choices,
            revealed: false,
        }
    }

    pub fn view<'a, Message: Clone + 'static>(self) -> Vec<Element<'a, Message>> {
        let choices = self.choices.into_iter().map(|(title, facts)| {
            crate::settings_widgets::titled(title, facts_card::<Message>(facts))
        });
        std::iter::once(facts_card(self.setup))
            .chain(choices)
            .collect()
    }

    /// Each row, and the title of each card with one, as a line of text.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lines(&self) -> Vec<String> {
        let choices = self.choices.iter().flat_map(|(title, facts)| {
            std::iter::once(title.clone()).chain(facts.iter().map(Fact::line))
        });
        self.setup.iter().map(Fact::line).chain(choices).collect()
    }
}

/// `value` under `name`, with what it was beneath if it `changed` from that.
fn replacing(
    name: &'static str,
    value: impl Into<String>,
    former: Option<&str>,
    changed: bool,
) -> Fact {
    let value = value.into();
    let detail = match former.filter(|_| changed) {
        Some(former) if former != value => format!("Was {former}"),
        Some(_) => "Changed".to_owned(),
        None => String::new(),
    };
    Fact::new(name, value, detail)
}

/// Which of several agents the one at `index` is: a run takes the first that
/// can.
fn place(index: usize) -> String {
    match index {
        0 => "First choice".to_owned(),
        1 => "Second choice".to_owned(),
        2 => "Third choice".to_owned(),
        _ => format!("Choice {}", index + 1),
    }
}

/// One agent a command can run on.
fn variant_facts(variant: &Variant, former: Option<&Variant>, models: &Models) -> Vec<Fact> {
    let mut facts = vec![
        replacing(
            "Agent",
            variant.provider.label(),
            former.map(|former| former.provider.label()),
            former.is_some_and(|former| former.provider != variant.provider),
        )
        .by(variant.provider),
    ];
    let mut choice = |name, of: &dyn Fn(&Variant) -> Option<String>, changed: bool| {
        let said = |variant: &Variant| of(variant).unwrap_or_else(|| DEFAULT.to_owned());
        let was = former.map(said);
        // Two agents can give one model different names.
        let changed = changed || was.as_ref().is_some_and(|was| *was != said(variant));
        // An agent's own default goes without saying, unless it is a change.
        if changed || of(variant).is_some() {
            facts.push(replacing(name, said(variant), was.as_deref(), changed));
        }
    };
    choice(
        "Model",
        &|variant| {
            let model = variant.model.as_deref()?;
            Some(models.label(variant.provider, model).into_owned())
        },
        former.is_some_and(|former| former.model != variant.model),
    );
    choice(
        "Effort",
        &|variant| {
            let effort = variant.reasoning_effort.as_deref()?;
            Some(effort_label(effort).into_owned())
        },
        former.is_some_and(|former| former.reasoning_effort != variant.reasoning_effort),
    );
    let permissions = |variant: &Variant| {
        permission_label(variant.provider, variant.permission_mode.as_deref()).to_owned()
    };
    let was = former.map(permissions);
    facts.push(replacing(
        "Permissions",
        permissions(variant),
        was.as_deref(),
        // Two agents can give one mode different names.
        former.is_some_and(|former| {
            former.permission_mode != variant.permission_mode
                || permissions(former) != permissions(variant)
        }),
    ));
    facts
}

fn accounts_label(accounts: &Accounts, known: &[AccountChoice]) -> String {
    match accounts {
        Accounts::Auto => AUTO.to_owned(),
        Accounts::Pinned(ids) if ids.is_empty() => "No pinned accounts".to_owned(),
        Accounts::Pinned(ids) => ids
            .iter()
            .map(|id| account_label(known, id))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

const fn session_label(session: Session) -> &'static str {
    match session {
        Session::Foreground => "Opens as a pane in its project",
        Session::Background => "Runs in the background and notifies when done",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variant(provider: Provider) -> Variant {
        Variant {
            provider,
            model: Some("offline".into()),
            reasoning_effort: Some("xhigh".into()),
            permission_mode: Some("full-access".into()),
        }
    }

    fn definition() -> Definition {
        Definition {
            name: "Ship checklist".into(),
            description: "Verify the release before tagging".into(),
            accepts: Accepts::PullRequest,
            prompt: "Check formatting, tests and changelog.".into(),
            input_label: None,
            variants: vec![variant(Provider::Codex)],
            accounts: Accounts::Auto,
            session: Session::Background,
        }
    }

    fn lines(definition: &Definition, former: Option<&Definition>) -> String {
        let titled = &former.unwrap_or(definition).name;
        CommandReview::new(titled, definition, former, &[], &Models::default())
            .lines()
            .join("\n")
    }

    /// The review says all a command is set up as, in words.
    #[test]
    fn a_review_describes_settings_without_internal_identifiers() {
        let mut asked = definition();
        let hidden = Uuid::from_u128(0xdead_beef);
        let known: AccountId = "codex/system".parse().unwrap();
        asked.input_label = Some("Focus area".into());
        asked.accounts = Accounts::Pinned(vec![
            known.clone(),
            format!("claude/{hidden}").parse().unwrap(),
        ]);
        let accounts = [AccountChoice {
            id: known,
            provider: Provider::Codex,
            label: "Work Codex".into(),
            new_chats: false,
        }];
        let review = CommandReview::new(&asked.name, &asked, None, &accounts, &Models::default());
        assert!(!review.revealed);
        assert_eq!(
            review.lines(),
            [
                "Description: Verify the release before tagging",
                "Runs on: A pull request",
                "Asks for: Focus area",
                "How it runs: Runs in the background and notifies when done",
                "Accounts: Work Codex, another Claude Code account",
                "Agent: Codex",
                "Model: offline",
                "Effort: Extra high",
                &format!(
                    "Permissions: {}",
                    permission_label(Provider::Codex, Some("full-access"))
                ),
            ]
        );
    }

    /// A change is reviewed with what it replaces, wherever the two differ.
    #[test]
    fn a_change_shows_what_it_replaces() {
        let former = definition();
        assert_eq!(lines(&former, Some(&former)), lines(&former, None));

        let mut changed = definition();
        changed.name = "Ship it".into();
        changed.input_label = Some("Version".into());
        changed.variants[0].model = None;
        changed.variants.push(variant(Provider::Claude));
        let said = lines(&changed, Some(&former));
        for expected in [
            "Name: Ship it (Was Ship checklist)\n",
            "Asks for: Version (Was Nothing)\n",
            "First choice\nAgent: Codex\nModel: Default (Was offline)\n",
            "Second choice (new)\nAgent: Claude Code\n",
        ] {
            assert!(said.contains(expected), "{expected} in {said}");
        }

        // Its new name is said even where what it replaces can't be read.
        let unread = CommandReview::new(&former.name, &changed, None, &[], &Models::default());
        assert!(unread.lines().contains(&"Name: Ship it".to_owned()));

        // A description's own lines are nothing hidden.
        let mut described = definition();
        described.description = "Verify the release.\nThen tag it.".into();
        let review = CommandReview::new(
            &former.name,
            &former,
            Some(&described),
            &[],
            &Models::default(),
        );
        assert!(!review.revealed, "{:?}", review.lines());

        // The other way round, what goes is said too.
        let said = lines(&former, Some(&changed));
        assert!(said.contains("Asks for: Nothing (Was Version)"), "{said}");
        assert!(
            said.contains("Second choice (removed)\nAgent: Claude Code"),
            "{said}"
        );

        // Two accounts this window doesn't list read alike, and still differ.
        let pinned = |id| {
            let account = format!("claude/{}", Uuid::from_u128(id));
            Definition {
                accounts: Accounts::Pinned(vec![account.parse().unwrap()]),
                ..definition()
            }
        };
        let said = lines(&pinned(2), Some(&pinned(1)));
        assert!(
            said.contains("Accounts: another Claude Code account (Changed)"),
            "{said}"
        );
    }

    /// One mode under two agents is two permissions when they name it apart.
    #[test]
    fn a_command_moved_to_another_agent_shows_what_its_permission_was() {
        let with = |provider| {
            let mut definition = definition();
            definition.variants[0] = Variant {
                provider,
                model: None,
                reasoning_effort: None,
                permission_mode: Some("auto".into()),
            };
            definition
        };
        let said = lines(&with(Provider::Muse), Some(&with(Provider::Claude)));
        assert!(
            said.ends_with("Permissions: Ask on request (Was Auto)"),
            "{said}"
        );
    }

    /// A model is called what the agent running it calls it.
    #[test]
    fn a_review_names_models_as_their_agents_do() {
        let named = |provider, label: &str| {
            let model = crate::chat::Model {
                id: "offline".into(),
                label: label.into(),
                reasoning: Vec::new(),
            };
            (provider, vec![model])
        };
        let models = Models {
            latest: [
                named(Provider::Codex, "GPT-6 Luna"),
                named(Provider::Claude, "Opus"),
            ]
            .into(),
            accounts: Default::default(),
        };
        let (former, mut asked) = (definition(), definition());
        let review = CommandReview::new(&asked.name, &asked, None, &[], &models);
        assert!(review.lines().contains(&"Model: GPT-6 Luna".to_owned()));
        // One ID under two agents is two models when they name it apart.
        asked.variants = vec![variant(Provider::Claude)];
        let review = CommandReview::new(&former.name, &asked, Some(&former), &[], &models);
        assert!(
            review
                .lines()
                .contains(&"Model: Opus (Was GPT-6 Luna)".to_owned()),
            "{:?}",
            review.lines()
        );
    }

    /// What an agent wrote can't pass for a row it isn't.
    #[test]
    fn a_review_writes_out_what_does_not_show() {
        let mut asked = definition();
        asked.input_label = Some("Version\nPermissions: Plan\u{202e}".into());
        let review = CommandReview::new(&asked.name, &asked, None, &[], &Models::default());
        assert!(review.revealed);
        assert!(
            review
                .lines()
                .contains(&"Asks for: Version\\u{a}Permissions: Plan\\u{202e}".to_owned())
        );
    }
}
