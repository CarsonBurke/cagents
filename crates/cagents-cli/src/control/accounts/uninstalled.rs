//! Providers whose CLI isn't on the selected device and that have no account.
//! A report still has a row for the login each one's CLI would use, which is
//! no account anyone can choose, so the app and these commands say what is
//! missing instead.
use super::*;
use cagents::{account::info::AccountInfo, agent::Provider};

/// Those providers of `report`, which the daemon `limited` to one where it
/// was. Empty where the daemon can't say, so nothing is hidden on a guess.
pub(super) fn among(
    client: &mut ControlClient,
    report: &Report,
    limited: Option<Provider>,
) -> Vec<Provider> {
    let bare = bare(&report.accounts);
    if bare.is_empty() {
        return bare;
    }
    let installed =
        super::super::models::fetch_report(client, effective_authority(), limited, None, false)
            .ok()
            .flatten();
    missing(bare, installed.as_ref())
}

/// The providers that `accounts` has nothing of but an own login that no one
/// has named, signed in to or used.
fn bare(accounts: &[AccountInfo]) -> Vec<Provider> {
    let unused = |account: &AccountInfo| {
        account.id.as_str().ends_with("/system")
            && super::raw_name(account).is_none()
            && account.registered_identity.is_none()
            && account.observed_identity.is_none()
            && account.usage.is_none()
            && account.remaining.is_empty()
            && !account.selected_by_caller
    };
    Provider::ALL
        .into_iter()
        .filter(|provider| {
            let mut own = accounts
                .iter()
                .filter(|account| account.provider == *provider)
                .peekable();
            own.peek().is_some() && own.all(unused)
        })
        .collect()
}

fn missing(
    mut bare: Vec<Provider>,
    installed: Option<&cagents::model_catalog::Report>,
) -> Vec<Provider> {
    bare.retain(|provider| {
        installed.is_some_and(|report| {
            report
                .providers
                .iter()
                .any(|known| known.provider == *provider && !known.installed)
        })
    });
    bare
}

/// "vibe isn't installed", naming the device where one is selected.
pub(super) fn notice(missing: &[Provider]) -> Option<String> {
    let (last, before) = missing.split_last()?;
    let on = cagents::device::selected()
        .map(|device| format!(" on {}", super::super::format::visible(&device.name)))
        .unwrap_or_default();
    Some(if before.is_empty() {
        format!("{} isn't installed{on}", last.executable())
    } else {
        let before: Vec<_> = before
            .iter()
            .map(|provider| provider.executable())
            .collect();
        format!(
            "{} and {} aren't installed{on}",
            before.join(", "),
            last.executable()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::model_catalog::{ProviderModels, Report as Catalog};

    fn own(provider: Provider) -> AccountInfo {
        AccountInfo {
            provider,
            default_for_new_chats: true,
            ..super::super::account_info(&format!("{}/system", provider.executable()))
        }
    }

    fn catalog(installed: &[(Provider, bool)]) -> Catalog {
        Catalog {
            sampled_at: 0,
            providers: installed
                .iter()
                .map(|(provider, installed)| ProviderModels {
                    provider: *provider,
                    installed: *installed,
                    accounts: 1,
                    available_accounts: 1,
                    observed_at: None,
                    default_model: None,
                    models: vec![],
                })
                .collect(),
            diagnostics: vec![],
        }
    }

    /// Only what nobody could use is left out: a login that was used, named
    /// or runs the caller stays, and so does every other account.
    #[test]
    fn only_an_unused_own_login_is_taken_for_no_account() {
        let named = AccountInfo {
            label: Some("Work".into()),
            ..own(Provider::Codex)
        };
        let running = AccountInfo {
            selected_by_caller: true,
            ..own(Provider::Muse)
        };
        let added = AccountInfo {
            id: "opencode/a84362d7-c93d-4130-af49-34e6fd23b531"
                .parse()
                .unwrap(),
            ..own(Provider::OpenCode)
        };
        let accounts = [
            own(Provider::Claude),
            named,
            running,
            own(Provider::OpenCode),
            added,
            own(Provider::Vibe),
        ];
        let bare = bare(&accounts);
        assert_eq!(bare, [Provider::Claude, Provider::Vibe]);

        let read = catalog(&[
            (Provider::Claude, true),
            (Provider::Codex, false),
            (Provider::Vibe, false),
        ]);
        assert_eq!(missing(bare.clone(), Some(&read)), [Provider::Vibe]);
        // A daemon that can't say hides nothing.
        assert!(missing(bare, None).is_empty());
    }

    #[test]
    fn a_notice_names_every_provider_that_is_missing() {
        assert_eq!(notice(&[]), None);
        assert_eq!(notice(&[Provider::Vibe]).unwrap(), "vibe isn't installed");
        assert_eq!(
            notice(&[Provider::Antigravity, Provider::Muse, Provider::Vibe]).unwrap(),
            "agy, muse and vibe aren't installed"
        );
    }

    /// The same provider is said to be missing, and not listed, wherever
    /// accounts are; scripts keep its row.
    #[test]
    fn a_missing_provider_is_a_line_and_not_an_account() {
        let report = Report {
            sampled_at: 0,
            caller: None,
            accounts: vec![own(Provider::Claude), own(Provider::Vibe)],
            diagnostics: vec![],
        };
        let missing = [Provider::Vibe];
        let listed = list::output(&report, None, false, &missing);
        assert_eq!(
            listed.human.matches("own login").count(),
            1,
            "{}",
            listed.human
        );
        assert!(
            listed.human.ends_with("\n\nvibe isn't installed"),
            "{}",
            listed.human
        );
        assert_eq!(listed.data["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(listed.data["not_installed"], json!(["vibe"]));

        let info = human(&report, false, None, None, None, &missing);
        assert!(!info.contains("\nvibe  own login"), "{info}");
        assert!(info.ends_with("\n\nvibe isn't installed"), "{info}");

        let of = |typed: &str, provider| {
            reference::explained(
                &report.accounts,
                &typed.parse().unwrap(),
                provider,
                provider,
                &missing,
            )
            .unwrap_err()
            .message
        };
        assert_eq!(of("vibe", None), "vibe isn't installed");
        assert_eq!(of("work", Some(Provider::Vibe)), "vibe isn't installed");
        let other = of("nosuch", None);
        assert!(
            other.contains("Name one of these:\n  claude  own login"),
            "{other}"
        );
        assert!(!other.contains("vibe"), "{other}");
    }
}
