//! How a person or agent names an account on the command line: its stable
//! ID, or what it is called (its email or label), or an email's local part.
//!
//! A name is resolved against the accounts the selected daemon reports, so
//! `--device` resolves that device's accounts. Resolution never guesses: a
//! name that matches nothing, or more than one account, is refused with the
//! accounts that could have been meant.
use super::{AccountId, info::AccountInfo};
use crate::agent::Provider;

/// An account as a command names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRef {
    /// A stable ID, such as `claude/system`; used as it is, without a lookup.
    Id(AccountId),
    /// What an account is called, optionally within one provider, as in
    /// `claude/plan1`.
    Name {
        provider: Option<Provider>,
        name: String,
    },
}

/// The forms an account reference takes, for help text and errors.
pub const FORMS: &str = "an account's email, label, or the part of its email before @ (such as plan1), optionally after its provider (claude/plan1), or its ID";

impl std::str::FromStr for AccountRef {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("Name an account: {FORMS}"));
        }
        // An account home is not how a command names its account.
        if value.starts_with('/') || value.starts_with("~/") {
            return Err(format!("That is a path. Name an account instead: {FORMS}"));
        }
        let known = value.split_once('/').and_then(|(provider, name)| {
            Provider::ALL
                .into_iter()
                .find(|known| known.executable().eq_ignore_ascii_case(provider))
                .map(|provider| (provider, name.trim()))
        });
        // An ID as the daemon stores it, however it was typed: Claude/System
        // or an uppercase UUID name the same account as claude/system.
        if let Some((provider, name)) = known {
            let key = match uuid::Uuid::parse_str(name) {
                Ok(uuid) => Some(uuid.hyphenated().to_string()),
                Err(_) if name.eq_ignore_ascii_case("system") => Some("system".into()),
                Err(_) => None,
            };
            if let Some(Ok(id)) = key.map(|key| format!("{}/{key}", provider.executable()).parse())
            {
                return Ok(Self::Id(id));
            }
        }
        if let Ok(id) = value.parse() {
            return Ok(Self::Id(id));
        }
        let (provider, name) = match known {
            Some((provider, name)) => (Some(provider), name),
            None => (None, value),
        };
        if name.is_empty() {
            return Err(format!("Name an account after {value}: {FORMS}"));
        }
        Ok(Self::Name {
            provider,
            name: name.to_owned(),
        })
    }
}

impl std::fmt::Display for AccountRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Id(id) => id.fmt(formatter),
            Self::Name {
                provider: Some(provider),
                name,
            } => write!(formatter, "{}/{name}", provider.executable()),
            Self::Name {
                provider: None,
                name,
            } => formatter.write_str(name),
        }
    }
}

/// Why a reference names no single account.
#[derive(Debug, Clone, PartialEq)]
pub enum Unresolved<'a> {
    /// Nothing is called that; these are the accounts it could name.
    Unknown(Vec<&'a AccountInfo>),
    /// More than one account is called that.
    Ambiguous(Vec<&'a AccountInfo>),
}

impl AccountRef {
    /// The one account in `accounts` this names, within `provider` when the
    /// command already implies one. An ID resolves to itself, known or not:
    /// the daemon judges an ID it does not know, as it always has.
    ///
    /// A name matches an account's label or email exactly, ignoring case,
    /// and otherwise the part of its email before `@`. Where more than one
    /// account matches and exactly one of them is active, that one is meant:
    /// an archived account is kept only for the session still running on it.
    pub fn resolve<'a>(
        &self,
        accounts: &'a [AccountInfo],
        provider: Option<Provider>,
    ) -> Result<AccountId, Unresolved<'a>> {
        let (named, name) = match self {
            Self::Id(id) => return Ok(id.clone()),
            Self::Name { provider, name } => (*provider, name),
        };
        let candidates: Vec<&AccountInfo> = accounts
            .iter()
            .filter(|account| {
                [named, provider]
                    .into_iter()
                    .flatten()
                    .all(|provider| account.provider == provider)
            })
            .collect();
        let wanted = name.to_lowercase();
        let matching = |matches: &dyn Fn(&AccountInfo) -> bool| -> Vec<&'a AccountInfo> {
            candidates
                .iter()
                .copied()
                .filter(|account| matches(account))
                .collect()
        };
        let mut found =
            matching(&|account| names(account).any(|known| known.to_lowercase() == wanted));
        if found.is_empty() {
            found = matching(&|account| {
                emails(account)
                    .filter_map(|email| email.split_once('@'))
                    .any(|(local, _)| local.to_lowercase() == wanted)
            });
        }
        if found.len() > 1 {
            let active: Vec<_> = found.iter().copied().filter(|a| !a.archived).collect();
            if active.len() == 1 {
                found = active;
            }
        }
        match found.as_slice() {
            [account] => Ok(account.id.clone()),
            [] => Err(Unresolved::Unknown(candidates)),
            _ => Err(Unresolved::Ambiguous(found)),
        }
    }

    /// The shortest reference that names `account` alone among `accounts`
    /// without a provider implied: the part of its email before `@`, its
    /// email or label, either after its provider, or else its ID.
    /// Only forms `shows_as_typed` accepts are offered, beside the built-in
    /// refusal of space around a form and of characters that show nothing.
    pub fn shortest(
        account: &AccountInfo,
        accounts: &[AccountInfo],
        shows_as_typed: impl Fn(&str) -> bool,
    ) -> String {
        let mut forms: Vec<String> = emails(account)
            .filter_map(|email| email.split_once('@').map(|(local, _)| local.to_owned()))
            .chain(names(account).map(str::to_owned))
            .filter(|form| typeable(form) && shows_as_typed(form))
            .collect();
        let qualified: Vec<String> = forms
            .iter()
            .map(|form| format!("{}/{form}", account.provider.executable()))
            .collect();
        forms.extend(qualified);
        forms
            .into_iter()
            .find(|form| {
                form.parse::<Self>().is_ok_and(|reference| {
                    matches!(reference, Self::Name { .. })
                        && reference
                            .resolve(accounts, None)
                            .is_ok_and(|id| id == account.id)
                })
            })
            .unwrap_or_else(|| account.id.to_string())
    }
}

/// Whether `form` can be typed as it reads: no surrounding space, and no
/// character that shows nothing or turns the text around.
fn typeable(form: &str) -> bool {
    !form.is_empty()
        && form.trim() == form
        && !form.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
        })
}

/// Every email an account is known by: the one it was added with, then the
/// one its CLI last reported.
fn emails(account: &AccountInfo) -> impl Iterator<Item = &str> {
    [&account.registered_identity, &account.observed_identity]
        .into_iter()
        .filter_map(|identity| identity.as_ref()?.email.as_deref())
        .filter(|email| !email.trim().is_empty())
}

/// Everything an account is called: its label and its emails.
fn names(account: &AccountInfo) -> impl Iterator<Item = &str> {
    account
        .label
        .as_deref()
        .filter(|label| !label.trim().is_empty())
        .into_iter()
        .chain(emails(account))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::Identity;

    fn account(id: &str, label: Option<&str>, email: Option<&str>) -> AccountInfo {
        let id: AccountId = id.parse().unwrap();
        let provider = Provider::ALL
            .into_iter()
            .find(|provider| {
                id.as_str()
                    .starts_with(&format!("{}/", provider.executable()))
            })
            .unwrap();
        AccountInfo {
            id,
            provider,
            label: label.map(str::to_owned),
            registered_identity: email.map(|email| Identity {
                email: Some(email.into()),
                ..Default::default()
            }),
            observed_identity: None,
            identity_conflict: false,
            selected_by_caller: false,
            default_for_new_chats: false,
            archived: false,
            usage: None,
            remaining: vec![],
            credits: None,
            credits_remaining_fraction: None,
            credits_remaining: None,
            age_ms: None,
            stale: false,
            detail: None,
        }
    }

    const PLAN1: &str = "claude/98e4e119-5b1f-4657-a63c-7b3e581dca83";
    const PLAN2: &str = "claude/a84362d7-c93d-4130-af49-34e6fd23b531";
    const SHARED_CLAUDE: &str = "claude/d67d88ca-dded-45f9-882c-fd5d96064159";

    fn accounts() -> Vec<AccountInfo> {
        vec![
            account("claude/system", None, Some("someone@example.invalid")),
            account("codex/system", None, Some("shared@example.invalid")),
            account(SHARED_CLAUDE, None, Some("shared@example.invalid")),
            account(PLAN1, None, Some("plan1@example.invalid")),
            account(PLAN2, Some("Work"), Some("plan2@example.invalid")),
            account("agy/system", None, None),
        ]
    }

    fn resolve(reference: &str, provider: Option<Provider>) -> Result<String, String> {
        let accounts = accounts();
        reference
            .parse::<AccountRef>()
            .unwrap()
            .resolve(&accounts, provider)
            .map(|id| id.to_string())
            .map_err(|error| match error {
                Unresolved::Unknown(candidates) => format!("unknown among {}", candidates.len()),
                Unresolved::Ambiguous(found) => format!(
                    "ambiguous: {}",
                    found
                        .iter()
                        .map(|account| account.id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            })
    }

    #[test]
    fn an_id_is_used_as_it_is_even_when_unlisted() {
        assert_eq!(resolve(PLAN1, None).unwrap(), PLAN1);
        assert_eq!(resolve("claude/system", None).unwrap(), "claude/system");
        let unlisted = "claude/00000000-0000-4000-8000-000000000001";
        assert_eq!(resolve(unlisted, None).unwrap(), unlisted);
        // An ID typed in another case is still that ID.
        assert_eq!(resolve("Claude/System", None).unwrap(), "claude/system");
        assert_eq!(
            resolve(&PLAN1.to_uppercase(), Some(Provider::Claude)).unwrap(),
            PLAN1
        );
        let uuid = PLAN1.strip_prefix("claude/").unwrap();
        assert_eq!(
            resolve(&format!("claude/{}", uuid.to_uppercase()), None).unwrap(),
            PLAN1
        );
        assert_eq!(
            resolve(&format!("claude/{}", uuid.replace('-', "")), None).unwrap(),
            PLAN1
        );
    }

    #[test]
    fn an_email_label_or_local_part_names_an_account_ignoring_case() {
        assert_eq!(resolve("plan1@example.invalid", None).unwrap(), PLAN1);
        assert_eq!(resolve("PLAN1@Example.invalid", None).unwrap(), PLAN1);
        assert_eq!(resolve("plan1", None).unwrap(), PLAN1);
        assert_eq!(resolve("Plan2", None).unwrap(), PLAN2);
        assert_eq!(resolve("work", None).unwrap(), PLAN2);
        assert_eq!(resolve("claude/plan1", None).unwrap(), PLAN1);
        // A provider the command implies narrows the search.
        assert_eq!(resolve("plan1", Some(Provider::Claude)).unwrap(), PLAN1);
        assert_eq!(
            resolve("plan1", Some(Provider::Codex)).unwrap_err(),
            "unknown among 1"
        );
        // A provider in the reference and the command's must agree.
        assert_eq!(
            resolve("claude/plan1", Some(Provider::Codex)).unwrap_err(),
            "unknown among 0"
        );
    }

    #[test]
    fn a_name_two_accounts_share_is_refused_until_a_provider_tells_them_apart() {
        let both = format!("ambiguous: codex/system, {SHARED_CLAUDE}");
        assert_eq!(resolve("shared@example.invalid", None).unwrap_err(), both);
        assert_eq!(resolve("shared", None).unwrap_err(), both);
        assert_eq!(
            resolve("shared", Some(Provider::Codex)).unwrap(),
            "codex/system"
        );
        assert_eq!(resolve("claude/shared", None).unwrap(), SHARED_CLAUDE);
    }

    #[test]
    fn a_name_two_accounts_of_one_provider_share_is_refused() {
        let mut accounts = accounts();
        accounts.push(account(
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11",
            Some("plan1"),
            None,
        ));
        let reference: AccountRef = "plan1".parse().unwrap();
        // The label matches exactly, which the other's local part does not.
        assert_eq!(
            reference.resolve(&accounts, None).unwrap().as_str(),
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11"
        );
        accounts.last_mut().unwrap().label = Some("PLAN1@example.invalid".into());
        let Err(Unresolved::Ambiguous(found)) = "plan1@example.invalid"
            .parse::<AccountRef>()
            .unwrap()
            .resolve(&accounts, Some(Provider::Claude))
        else {
            panic!("ambiguous within one provider")
        };
        assert_eq!(found.len(), 2);

        // Two of one provider's emails before @ alike name neither.
        let mut accounts = self::accounts();
        accounts.push(account(
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11",
            None,
            Some("plan1@elsewhere.invalid"),
        ));
        let Err(Unresolved::Ambiguous(found)) = "plan1"
            .parse::<AccountRef>()
            .unwrap()
            .resolve(&accounts, Some(Provider::Claude))
        else {
            panic!("an email's local part two accounts share is ambiguous")
        };
        assert_eq!(found.len(), 2);
        assert_eq!(
            "plan1@elsewhere.invalid"
                .parse::<AccountRef>()
                .unwrap()
                .resolve(&accounts, None)
                .unwrap()
                .as_str(),
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11"
        );
    }

    #[test]
    fn an_unknown_name_offers_the_accounts_it_could_have_meant() {
        assert_eq!(resolve("plan9", None).unwrap_err(), "unknown among 6");
        assert_eq!(
            resolve("plan9", Some(Provider::Claude)).unwrap_err(),
            "unknown among 4"
        );
        assert!("".parse::<AccountRef>().is_err());
        assert!("claude/".parse::<AccountRef>().is_err());
        // A slash after anything but a provider is part of a label.
        assert_eq!(
            "team/a".parse::<AccountRef>().unwrap(),
            AccountRef::Name {
                provider: None,
                name: "team/a".into()
            }
        );
    }

    #[test]
    fn an_active_account_is_meant_over_an_archived_one_of_the_same_name() {
        let mut accounts = accounts();
        let mut archived = account(
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11",
            None,
            Some("plan1@example.invalid"),
        );
        archived.archived = true;
        accounts.push(archived);
        let reference: AccountRef = "plan1".parse().unwrap();
        assert_eq!(reference.resolve(&accounts, None).unwrap().as_str(), PLAN1);
        // Alone, an archived account is still the one its name means; the
        // daemon says what it may be used for.
        accounts.retain(|account| account.id.as_str() != PLAN1);
        assert_eq!(
            reference.resolve(&accounts, None).unwrap().as_str(),
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11"
        );
    }

    #[test]
    fn the_shortest_reference_names_only_its_account() {
        let accounts = accounts();
        let shortest = |id: &str| {
            AccountRef::shortest(
                accounts.iter().find(|a| a.id.as_str() == id).unwrap(),
                &accounts,
                |_| true,
            )
        };
        assert_eq!(shortest(PLAN1), "plan1");
        assert_eq!(shortest("claude/system"), "someone");
        assert_eq!(shortest("codex/system"), "codex/shared");
        assert_eq!(shortest(SHARED_CLAUDE), "claude/shared");
        assert_eq!(shortest("agy/system"), "agy/system");
        // A name that can't be typed as it reads is never offered.
        let hidden = [account(
            PLAN1,
            Some("pl\u{200B}an"),
            Some("x\ny@example.invalid"),
        )];
        assert_eq!(AccountRef::shortest(&hidden[0], &hidden, |_| true), PLAN1);
        let plain = [account(PLAN1, None, Some("plan1@example.invalid"))];
        assert_eq!(
            AccountRef::shortest(&plain[0], &plain, |form| form != "plan1"),
            "plan1@example.invalid"
        );
    }
}
