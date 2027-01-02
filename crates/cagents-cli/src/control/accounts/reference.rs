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
    /// Its provider and name, or its ID where the daemon could not say what
    /// it is called.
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
/// implies one, with what the selected daemon calls it. A name is looked up
/// among the accounts the daemon reports; an ID is used as it is, and only
/// named back where the daemon knows it.
pub(in crate::control) fn resolve(
    reference: AccountRef,
    provider: Option<Provider>,
) -> Result<Resolved, AppError> {
    if let AccountRef::Id(id) = &reference {
        check_provider(&reference, provider)?;
        return Ok(match lookup(id) {
            Some((account, called)) => Resolved {
                shown: format!("{} {called}", account.executable()),
                called,
                id: id.clone(),
            },
            None => id.clone().into(),
        });
    }
    let named = check_provider(&reference, provider)?;
    let limited = named.or(provider);
    let mut client = control_daemon_client()?;
    let report = read_report(
        &mut client,
        effective_authority(),
        Query {
            provider: limited,
            account: None,
            refresh: false,
        },
    )?;
    let resolved = resolve_in(&report.accounts, &reference, provider, limited);
    match &resolved {
        Err(refused) if refused.kind == "unknown_account" => {
            let missing = super::uninstalled::among(&mut client, &report, limited);
            explained(&report.accounts, &reference, provider, limited, &missing)
        }
        _ => resolved,
    }
}

/// [`resolve_in`] for a reference that names no account: a provider that is
/// `missing` is offered no account of, and is said to be missing where the
/// reference or the command names it.
pub(super) fn explained(
    accounts: &[AccountInfo],
    reference: &AccountRef,
    provider: Option<Provider>,
    limited: Option<Provider>,
    missing: &[Provider],
) -> Result<Resolved, AppError> {
    let meant = missing.iter().find(|missing| {
        limited == Some(**missing)
            || matches!(reference, AccountRef::Name { name, .. }
                if name.eq_ignore_ascii_case(missing.executable()))
    });
    if let Some(notice) = meant.and_then(|meant| super::uninstalled::notice(&[*meant])) {
        return Err(AppError::new(
            "unknown_account",
            format!("{notice}, and has no accounts"),
        ));
    }
    let installed: Vec<AccountInfo> = accounts
        .iter()
        .filter(|account| !missing.contains(&account.provider))
        .cloned()
        .collect();
    resolve_in(&installed, reference, provider, limited)
}

/// The provider and name of the account `id` on the selected daemon, for a
/// message that would otherwise give only its ID.
pub(in crate::control) fn name_of(id: &AccountId) -> Option<String> {
    lookup(id).map(|(provider, called)| format!("{} {called}", provider.executable()))
}

/// The provider of the account `id` and what the selected daemon calls it,
/// where it can say.
fn lookup(id: &AccountId) -> Option<(Provider, String)> {
    let mut client = control_daemon_client().ok()?;
    let report = read_report(
        &mut client,
        effective_authority(),
        Query {
            provider: None,
            account: Some(id.clone()),
            refresh: false,
        },
    )
    .ok()?;
    let account = report.accounts.iter().find(|account| account.id == *id)?;
    Some((account.provider, called(account, &report.accounts)))
}

/// [`resolve`] for an optional `--account`, to its ID; an ID needs no
/// daemon read.
pub(in crate::control) fn resolve_optional(
    reference: Option<AccountRef>,
    provider: Option<Provider>,
) -> Result<Option<AccountId>, AppError> {
    reference
        .map(|reference| resolve_id(reference, provider))
        .transpose()
}

/// [`resolve`] to the ID alone, which for an ID needs no daemon read.
fn resolve_id(reference: AccountRef, provider: Option<Provider>) -> Result<AccountId, AppError> {
    check_provider(&reference, provider)?;
    match reference {
        AccountRef::Id(id) => Ok(id),
        reference => resolve(reference, provider).map(|resolved| resolved.id),
    }
}

/// The account `reference` names for `account info`, with the reference a
/// hint repeats to name it again: as typed, within the command's provider,
/// unless it would not read as it was typed.
pub(super) fn resolve_for_hint(
    reference: AccountRef,
    provider: Option<Provider>,
) -> Result<(AccountId, String), AppError> {
    let typed = match (&reference, provider) {
        (
            AccountRef::Name {
                provider: None,
                name,
            },
            Some(provider),
        ) => format!("{}/{name}", provider.executable()),
        (reference, _) => reference.to_string(),
    };
    let id = resolve_id(reference, provider)?;
    let typed = if super::super::format::visible(&typed) == typed {
        typed
    } else {
        id.to_string()
    };
    Ok((id, typed))
}

/// The provider `reference` names, refused where it is not the one the
/// command implies.
fn check_provider(
    reference: &AccountRef,
    implied: Option<Provider>,
) -> Result<Option<Provider>, AppError> {
    let named = match reference {
        AccountRef::Id(id) => Provider::ALL.into_iter().find(|provider| {
            id.as_str()
                .strip_prefix(provider.executable())
                .is_some_and(|key| key.starts_with('/'))
        }),
        AccountRef::Name { provider, .. } => *provider,
    };
    match (named, implied) {
        (Some(named), Some(implied)) if named != implied => {
            Err(mismatch(reference, named, implied))
        }
        _ => Ok(named),
    }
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
            format!(
                "No account is called \"{shown}\"{within} (an archived account goes by its ID). Name one of these:"
            ),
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
/// Only a name that reads as it is typed is offered, and not one that
/// `account default` reads as its keyword; otherwise the ID is. Names are
/// looked up among accounts in use and the caller's own, so any other archived
/// account goes by its ID.
pub(in crate::control) fn typeable(
    account: &AccountInfo,
    accounts: &[AccountInfo],
    limited: Option<Provider>,
) -> String {
    if account.archived && !account.selected_by_caller {
        return account.id.to_string();
    }
    let shortest = AccountRef::shortest(account, accounts, |form| {
        super::super::format::visible(form) == form && !form.eq_ignore_ascii_case("automatic")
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
/// as the provider's own login where it is one, or else its ID, which is
/// then all that names it. Two of one provider's accounts called alike
/// among `accounts` show the first eight characters of the ID's last
/// component beside the name. `--ids` gives the whole ID.
pub(in crate::control) fn called(account: &AccountInfo, accounts: &[AccountInfo]) -> String {
    let base = |account: &AccountInfo| {
        let system = account.id.as_str().ends_with("/system");
        match (super::display_name(account), system) {
            (Some(name), true) => format!("{name} (own login)"),
            (Some(name), false) => name,
            (None, true) => "own login".into(),
            (None, false) => account.id.to_string(),
        }
    };
    let name = base(account);
    let alike = accounts.iter().any(|other| {
        other.id != account.id && other.provider == account.provider && base(other) == name
    });
    if alike && name != account.id.as_str() {
        let key = account
            .id
            .as_str()
            .rsplit_once('/')
            .map_or(account.id.as_str(), |(_, key)| key);
        format!("{name} ({})", key.get(..8).unwrap_or(key))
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
            "\"shared\" names more than one account. Name one of these:\n  codex  shared@example.invalid (own login)  as codex/shared\n  claude  shared@example.invalid  as claude/shared"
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
                .starts_with("No account is called \"plan9\" among claude accounts (an archived account goes by its ID). Name one of these:\n  claude  me@example.invalid (own login)  as me\n"),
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
        let id_mismatch =
            check_provider(&"claude/system".parse().unwrap(), Some(Provider::Codex)).unwrap_err();
        assert_eq!(
            id_mismatch.message,
            "\"claude/system\" names a claude account, but this command uses codex accounts"
        );
        assert_eq!(
            check_provider(&"plan1".parse().unwrap(), Some(Provider::Codex)).unwrap(),
            None
        );
        assert_eq!(
            mismatched.message,
            "\"claude/plan1\" names a claude account, but this command uses codex accounts"
        );
    }

    #[test]
    fn alike_named_brokered_accounts_show_their_digest_prefixes() {
        let accounts = [
            named(
                "omp/openai-codex/0123456789abcdef",
                Provider::Omp,
                Some("shared@example.invalid"),
            ),
            named(
                "omp/openai-codex/fedcba9876543210",
                Provider::Omp,
                Some("shared@example.invalid"),
            ),
        ];
        let ambiguous = resolve_in(&accounts, &"shared".parse().unwrap(), None, None).unwrap_err();
        assert_eq!(ambiguous.kind, "ambiguous_account");
        assert_eq!(
            ambiguous.message,
            concat!(
                "\"shared\" names more than one account. Name one of these:\n",
                "  omp  shared@example.invalid (01234567)  as omp/openai-codex/0123456789abcdef\n",
                "  omp  shared@example.invalid (fedcba98)  as omp/openai-codex/fedcba9876543210",
            ),
        );
    }

    #[test]
    fn an_account_is_called_by_its_name_and_its_id_only_when_nothing_else_tells_it_apart() {
        let mut accounts = accounts();
        assert_eq!(
            called(&accounts[0], &accounts),
            "me@example.invalid (own login)"
        );
        // Another provider's account of the same name is told apart by its
        // provider, which a row shows beside it.
        assert_eq!(called(&accounts[2], &accounts), "shared@example.invalid");
        assert_eq!(called(&accounts[4], &accounts), "own login");
        accounts.push(named(
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11",
            Provider::Claude,
            Some("shared@example.invalid"),
        ));
        assert_eq!(
            called(&accounts[2], &accounts),
            "shared@example.invalid (d67d88ca)"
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
