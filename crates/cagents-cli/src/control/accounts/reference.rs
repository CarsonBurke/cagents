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

/// The account `reference` names, within `provider` where the command
/// implies one. An ID is used as it is, without asking the daemon; a name is
/// looked up among the accounts the selected daemon reports.
pub(in crate::control) fn resolve(
    reference: AccountRef,
    provider: Option<Provider>,
) -> Result<AccountId, AppError> {
    if let AccountRef::Id(id) = reference {
        return Ok(id);
    }
    let mut client = control_daemon_client()?;
    let report = read_report(
        &mut client,
        Authority::from_environment(),
        Query {
            provider: None,
            account: None,
            refresh: false,
        },
    )?;
    resolve_in(&report.accounts, &reference, provider)
}

/// [`resolve`] for an optional `--account`.
pub(in crate::control) fn resolve_optional(
    reference: Option<AccountRef>,
    provider: Option<Provider>,
) -> Result<Option<AccountId>, AppError> {
    reference
        .map(|reference| resolve(reference, provider))
        .transpose()
}

/// [`resolve`] among `accounts` the daemon reported. A refusal lists the
/// accounts the reference could have meant, each by name and by a
/// reference that names it alone.
pub(super) fn resolve_in(
    accounts: &[AccountInfo],
    reference: &AccountRef,
    provider: Option<Provider>,
) -> Result<AccountId, AppError> {
    let within = provider
        .map(|provider| format!(" among {} accounts", provider.executable()))
        .unwrap_or_default();
    let shown = super::super::format::visible(&reference.to_string());
    let (kind, mut message, listed) = match reference.resolve(accounts, provider) {
        Ok(id) => return Ok(id),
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
            format!("No account is called \"{shown}\"{within}. Use one of these:"),
            candidates,
        ),
        Err(Unresolved::Ambiguous(found)) => (
            "ambiguous_account",
            format!("\"{shown}\" names more than one account{within}. Use one of these:"),
            found,
        ),
    };
    let rows: Vec<[String; 3]> = listed
        .iter()
        .map(|account| {
            [
                account.provider.executable().to_owned(),
                called(account, accounts),
                format!(
                    "--account {}",
                    super::super::format::shell_word(&AccountRef::shortest(account, accounts))
                ),
            ]
        })
        .collect();
    for row in &rows {
        message.push_str(&format!("\n  {}  {}  {}", row[0], row[1], row[2]));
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
                    "reference": AccountRef::shortest(account, accounts),
                }))
                .collect::<Vec<_>>(),
        })),
    })
}

/// A reference that names `account` alone on any command, given the
/// `accounts` the daemon reported. A report limited to one provider is
/// only that provider's accounts, so a name it gives is qualified by that
/// provider, which keeps it from naming another's account of that name.
pub(in crate::control) fn typeable(
    account: &AccountInfo,
    accounts: &[AccountInfo],
    limited: Option<Provider>,
) -> String {
    let shortest = AccountRef::shortest(account, accounts);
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

/// A reference to `account` that needs no other accounts to check it
/// against: its name after its provider, or its ID when nothing names it.
pub(in crate::control) fn qualified(account: &AccountInfo) -> String {
    match super::raw_name(account).filter(|name| name.trim() == *name) {
        Some(name) => format!("{}/{name}", account.provider.executable()),
        None => account.id.to_string(),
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
        let ambiguous = resolve_in(&accounts, &"shared".parse().unwrap(), None).unwrap_err();
        assert_eq!(ambiguous.kind, "ambiguous_account");
        assert_eq!(
            ambiguous.message,
            "\"shared\" names more than one account. Use one of these:\n  codex  shared@example.invalid (system login)  --account codex/shared\n  claude  shared@example.invalid  --account claude/shared"
        );
        assert!(!ambiguous.message.contains("d67d88ca"), "no UUIDs");
        let details = ambiguous.details.unwrap();
        assert_eq!(
            details["accounts"][1]["id"],
            "claude/d67d88ca-dded-45f9-882c-fd5d96064159"
        );
        assert_eq!(details["accounts"][1]["reference"], "claude/shared");

        let unknown =
            resolve_in(&accounts, &"plan9".parse().unwrap(), Some(Provider::Claude)).unwrap_err();
        assert_eq!(unknown.kind, "unknown_account");
        assert!(
            unknown
                .message
                .starts_with("No account is called \"plan9\" among claude accounts. Use one of these:\n  claude  me@example.invalid (system login)  --account me\n"),
            "{}",
            unknown.message
        );
        assert!(
            unknown
                .message
                .contains("  claude  plan1@example.invalid  --account plan1")
        );
        assert!(!unknown.message.contains("codex"), "{}", unknown.message);

        let none =
            resolve_in(&accounts, &"plan1".parse().unwrap(), Some(Provider::Omp)).unwrap_err();
        assert!(
            none.message.contains("there are none to choose from"),
            "{}",
            none.message
        );

        assert_eq!(
            resolve_in(&accounts, &"PLAN1".parse().unwrap(), Some(Provider::Claude))
                .unwrap()
                .as_str(),
            "claude/98e4e119-5b1f-4657-a63c-7b3e581dca83"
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
