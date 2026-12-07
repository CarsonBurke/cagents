//! Account references on the command line, resolved on the selected daemon.
use super::*;
use cagents::{
    account::{
        AccountId,
        info::AccountInfo,
        reference::{AccountRef, Unresolved},
    },
    agent::Provider,
};

/// An account a command named, with how its output names it back.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::control) struct Resolved {
    pub id: AccountId,
    /// Its provider and name where it was named by name, or the ID it was
    /// given as.
    pub shown: String,
    /// Its name alone, where its provider goes without saying.
    pub called: String,
}

impl From<AccountId> for Resolved {
    fn from(id: AccountId) -> Self {
        Self {
            shown: id.to_string(),
            called: id.to_string(),
            id,
        }
    }
}

/// The account `reference` names, within `provider` where the command
/// implies one. An ID is used as it is, without asking the daemon; a name is
/// looked up among the accounts the selected daemon reports.
pub(in crate::control) fn resolve(
    reference: AccountRef,
    provider: Option<Provider>,
) -> Result<Resolved, AppError> {
    let named = match &reference {
        AccountRef::Id(id) => return Ok(id.clone().into()),
        AccountRef::Name { provider, .. } => *provider,
    };
    if let (Some(named), Some(implied)) = (named, provider)
        && named != implied
    {
        return Err(mismatch(&reference, named, implied));
    }
    let limited = named.or(provider);
    let mut client = control_daemon_client()?;
    let report = read_report(
        &mut client,
        Authority::from_environment(),
        Query {
            provider: limited,
            account: None,
            refresh: false,
        },
    )?;
    resolve_in(&report.accounts, &reference, provider, limited)
}

/// The provider and name of the account `id` on the selected daemon, for a
/// message that would otherwise give only its ID.
pub(in crate::control) fn name_of(id: &AccountId) -> Option<String> {
    let mut client = control_daemon_client().ok()?;
    let report = read_report(
        &mut client,
        Authority::from_environment(),
        Query {
            provider: None,
            account: Some(id.clone()),
            refresh: false,
        },
    )
    .ok()?;
    let account = report.accounts.iter().find(|account| account.id == *id)?;
    Some(format!(
        "{} {}",
        account.provider.executable(),
        called(account, &report.accounts)
    ))
}

/// [`resolve`] for an optional `--account`, to its ID.
pub(in crate::control) fn resolve_optional(
    reference: Option<AccountRef>,
    provider: Option<Provider>,
) -> Result<Option<AccountId>, AppError> {
    reference
        .map(|reference| resolve(reference, provider).map(|resolved| resolved.id))
        .transpose()
}

fn mismatch(reference: &AccountRef, named: Provider, implied: Provider) -> AppError {
    AppError::new(
        "unknown_account",
        format!(
            "\"{}\" names a {} account, but this command uses {} accounts",
            super::super::format::visible(&reference.to_string()),
            named.executable(),
            implied.executable()
        ),
    )
}

/// [`resolve`] among `accounts` the daemon reported, which it `limited` to
/// one provider's where it was. A refusal lists the accounts the reference
/// could have meant, each by name and by a reference that names it alone.
pub(super) fn resolve_in(
    accounts: &[AccountInfo],
    reference: &AccountRef,
    provider: Option<Provider>,
    limited: Option<Provider>,
) -> Result<Resolved, AppError> {
    let within = provider
        .map(|provider| format!(" among {} accounts", provider.executable()))
        .unwrap_or_default();
    let shown = super::super::format::visible(&reference.to_string());
    let (kind, mut message, listed) = match reference.resolve(accounts, provider) {
        Ok(id) => {
            return Ok(match accounts.iter().find(|account| account.id == id) {
                Some(account) => {
                    let called = called(account, accounts);
                    Resolved {
                        shown: format!("{} {called}", account.provider.executable()),
                        called,
                        id,
                    }
                }
                None => id.into(),
            });
        }
        Err(Unresolved::Unknown(candidates)) if candidates.is_empty() => {
            return Err(AppError::new(
                "unknown_account",
                format!(
                    "No account is called \"{shown}\"{within}, and there are none to choose from"
                ),
            ));
        }
        Err(Unresolved::Unknown(candidates)) => (
            "unknown_account",
            format!("No account is called \"{shown}\"{within}. Name one of these:"),
            candidates,
        ),
        Err(Unresolved::Ambiguous(found)) => (
            "ambiguous_account",
            format!("\"{shown}\" names more than one account{within}. Name one of these:"),
            found,
        ),
    };
    for account in &listed {
        message.push_str(&format!(
            "\n  {}  {}  as {}",
            account.provider.executable(),
            called(account, accounts),
            super::super::format::shell_word(&typeable(account, accounts, limited))
        ));
    }
    Err(AppError {
        kind,
        message,
        details: Some(json!({
            "accounts": listed
                .iter()
                .map(|account| json!({
                    "id": account.id,
                    "provider": account.provider.executable(),
                    "name": super::raw_name(account),
                    "reference": typeable(account, accounts, limited),
                }))
                .collect::<Vec<_>>(),
        })),
    })
}

/// A reference that names `account` alone on any command, given the
/// `accounts` the daemon reported. A report limited to one provider is
/// only that provider's accounts, so a name it gives is qualified by that
/// provider, which keeps it from naming another's account of that name.
/// Only a name that reads as it is typed is offered; otherwise the ID is.
pub(in crate::control) fn typeable(
    account: &AccountInfo,
    accounts: &[AccountInfo],
    limited: Option<Provider>,
) -> String {
    let shortest = AccountRef::shortest(account, accounts, |form| {
        super::super::format::visible(form) == form
    });
    match (limited, shortest.parse::<AccountRef>()) {
        (
            Some(provider),
            Ok(AccountRef::Name {
                provider: None,
                name,
            }),
        ) => format!("{}/{name}", provider.executable()),
        _ => shortest,
    }
}

/// What a listing calls `account`: its label or email as it reads, marked
/// as the provider's system login where it is one, or else its ID, which is
/// then all that names it. Two of one provider's accounts called alike
/// among `accounts` keep their IDs beside the name, so each row names one.
pub(in crate::control) fn called(account: &AccountInfo, accounts: &[AccountInfo]) -> String {
    let base = |account: &AccountInfo| {
        let system = account.id.as_str().ends_with("/system");
        match (super::display_name(account), system) {
            (Some(name), true) => format!("{name} (system login)"),
            (Some(name), false) => name,
            (None, true) => "system login".into(),
            (None, false) => account.id.to_string(),
        }
    };
    let name = base(account);
    let alike = accounts.iter().any(|other| {
        other.id != account.id && other.provider == account.provider && base(other) == name
    });
    if alike && name != account.id.as_str() {
        format!("{name} ({})", account.id)
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(id: &str, provider: Provider, email: Option<&str>) -> AccountInfo {
        AccountInfo {
            provider,
            registered_identity: email.map(|email| cagents::account::Identity {
                email: Some(email.into()),
                ..Default::default()
            }),
            ..super::super::account_info(id)
        }
    }

    fn accounts() -> Vec<AccountInfo> {
        vec![
            named(
                "claude/system",
                Provider::Claude,
                Some("me@example.invalid"),
            ),
            named(
                "codex/system",
                Provider::Codex,
                Some("shared@example.invalid"),
            ),
            named(
                "claude/d67d88ca-dded-45f9-882c-fd5d96064159",
                Provider::Claude,
                Some("shared@example.invalid"),
            ),
            named(
                "claude/98e4e119-5b1f-4657-a63c-7b3e581dca83",
                Provider::Claude,
                Some("plan1@example.invalid"),
            ),
            named("agy/system", Provider::Antigravity, None),
        ]
    }

    #[test]
    fn a_refusal_names_each_account_it_could_mean_by_a_reference_that_works() {
        let accounts = accounts();
        let ambiguous = resolve_in(&accounts, &"shared".parse().unwrap(), None, None).unwrap_err();
        assert_eq!(ambiguous.kind, "ambiguous_account");
        assert_eq!(
            ambiguous.message,
            "\"shared\" names more than one account. Name one of these:\n  codex  shared@example.invalid (system login)  as codex/shared\n  claude  shared@example.invalid  as claude/shared"
        );
        assert!(!ambiguous.message.contains("d67d88ca"), "no UUIDs");
        let details = ambiguous.details.unwrap();
        assert_eq!(
            details["accounts"][1]["id"],
            "claude/d67d88ca-dded-45f9-882c-fd5d96064159"
        );
        assert_eq!(details["accounts"][1]["reference"], "claude/shared");

        let unknown = resolve_in(
            &accounts,
            &"plan9".parse().unwrap(),
            Some(Provider::Claude),
            None,
        )
        .unwrap_err();
        assert_eq!(unknown.kind, "unknown_account");
        assert!(
            unknown
                .message
                .starts_with("No account is called \"plan9\" among claude accounts. Name one of these:\n  claude  me@example.invalid (system login)  as me\n"),
            "{}",
            unknown.message
        );
        assert!(
            unknown
                .message
                .contains("  claude  plan1@example.invalid  as plan1")
        );
        assert!(!unknown.message.contains("codex"), "{}", unknown.message);

        let none = resolve_in(
            &accounts,
            &"plan1".parse().unwrap(),
            Some(Provider::Omp),
            None,
        )
        .unwrap_err();
        assert!(
            none.message.contains("there are none to choose from"),
            "{}",
            none.message
        );

        let resolved = resolve_in(
            &accounts,
            &"PLAN1".parse().unwrap(),
            Some(Provider::Claude),
            None,
        )
        .unwrap();
        assert_eq!(
            resolved.id.as_str(),
            "claude/98e4e119-5b1f-4657-a63c-7b3e581dca83"
        );
        assert_eq!(resolved.shown, "claude plan1@example.invalid");

        // A report the daemon limited to one provider has only its
        // accounts, so a reference offered from it carries the provider.
        let claude: Vec<_> = accounts
            .iter()
            .filter(|account| account.provider == Provider::Claude)
            .cloned()
            .collect();
        let limited = resolve_in(
            &claude,
            &"plan9".parse().unwrap(),
            Some(Provider::Claude),
            Some(Provider::Claude),
        )
        .unwrap_err();
        assert!(
            limited
                .message
                .contains("  claude  plan1@example.invalid  as claude/plan1"),
            "{}",
            limited.message
        );

        let mismatched = mismatch(
            &"claude/plan1".parse().unwrap(),
            Provider::Claude,
            Provider::Codex,
        );
        assert_eq!(
            mismatched.message,
            "\"claude/plan1\" names a claude account, but this command uses codex accounts"
        );
    }

    #[test]
    fn an_account_is_called_by_its_name_and_its_id_only_when_nothing_else_tells_it_apart() {
        let mut accounts = accounts();
        assert_eq!(
            called(&accounts[0], &accounts),
            "me@example.invalid (system login)"
        );
        // Another provider's account of the same name is told apart by its
        // provider, which a row shows beside it.
        assert_eq!(called(&accounts[2], &accounts), "shared@example.invalid");
        assert_eq!(called(&accounts[4], &accounts), "system login");
        accounts.push(named(
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11",
            Provider::Claude,
            Some("shared@example.invalid"),
        ));
        assert_eq!(
            called(&accounts[2], &accounts),
            "shared@example.invalid (claude/d67d88ca-dded-45f9-882c-fd5d96064159)"
        );
        let unnamed = named(
            "claude/c1d2e3f4-0d3c-4b5e-9d6f-2f0c3f0e9a11",
            Provider::Claude,
            None,
        );
        assert_eq!(
            called(&unnamed, &accounts),
            "claude/c1d2e3f4-0d3c-4b5e-9d6f-2f0c3f0e9a11"
        );
    }
}
