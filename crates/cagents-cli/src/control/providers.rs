use super::*;
use cagents::{
    account::provider_install::{
        ProviderStatus, ProviderStorage, ProviderUpdateResult,
        managed::{Install, Method},
    },
    agent::Provider,
};

pub(super) fn execute(command: ProviderCommand) -> Result<CommandOutput, AppError> {
    let client = || -> Result<ControlClient, AppError> {
        let mut client = control_daemon_client()?;
        client
            .authenticate(Authority::from_environment())
            .map_err(protocol_error)?;
        Ok(client)
    };
    match command {
        ProviderCommand::Status => {
            let providers = client()?.provider_status().map_err(protocol_error)?;
            output("provider.status", &providers)
        }
        ProviderCommand::Update { provider } => {
            let providers = client()?
                .provider_update(provider)
                .map_err(protocol_error)?;
            maintenance_output("provider.update", &providers)
        }
        ProviderCommand::Manage { provider } => {
            let providers = client()?
                .provider_manage(provider)
                .map_err(protocol_error)?;
            maintenance_output("provider.manage", &providers)
        }
        ProviderCommand::Storage { provider, clean } => storage(provider, clean),
    }
}

pub(super) fn storage(provider: Provider, clean: bool) -> Result<CommandOutput, AppError> {
    let install = Method::for_provider(provider)
        .and_then(Install::discover)
        .ok_or_else(|| {
            AppError::new(
                "provider_storage",
                "Managed storage is available for Claude Code and Oh My Pi",
            )
        })?;
    let storage = install.inspect(clean).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            AppError::new(
                "provider_storage_busy",
                format!(
                    "An update or cleanup for {} is already running",
                    install.method.name()
                ),
            )
        } else {
            AppError::new("provider_storage", error)
        }
    })?;
    storage_output(&storage)
}

fn storage_output(storage: &ProviderStorage) -> Result<CommandOutput, AppError> {
    let bytes = storage
        .published
        .iter()
        .fold(0_u64, |total, version| total.saturating_add(version.bytes));
    let rows = storage
        .published
        .iter()
        .map(|version| {
            [
                version.version.clone(),
                version.bytes.to_string(),
                if version.selected {
                    "selected"
                } else {
                    "retained"
                }
                .into(),
            ]
        })
        .collect();
    let versions = format::table(
        ["Version", "Bytes", "State"],
        rows,
        "No versions published.",
    );
    let mut human = format!(
        "{}\n{bytes} published bytes of {} allowed\n{versions}\n{} abandoned staging directories\n",
        storage.root.display(),
        storage.limit_bytes,
        storage.staging_directories,
    );
    if storage.removed_staging_directories != 0 {
        human.push_str(&format!(
            "Removed {} abandoned staging directories\n",
            storage.removed_staging_directories,
        ));
    }
    let data =
        serde_json::to_value(storage).map_err(|error| AppError::new("provider_storage", error))?;
    Ok(CommandOutput {
        command: "provider.storage",
        data,
        human,
    })
}

fn maintenance_output(
    command: &'static str,
    providers: &[ProviderStatus],
) -> Result<CommandOutput, AppError> {
    let outcome = if providers
        .iter()
        .any(|status| status.last_result == Some(ProviderUpdateResult::Failed))
    {
        WaitOutcome::Failed
    } else if providers
        .iter()
        .any(|status| status.last_result == Some(ProviderUpdateResult::Deferred))
    {
        WaitOutcome::Pending
    } else {
        WaitOutcome::Succeeded
    };
    let mut report = output(command, providers)?;
    report.data["outcome"] = json!(outcome);
    Ok(report)
}

fn output(command: &'static str, providers: &[ProviderStatus]) -> Result<CommandOutput, AppError> {
    let now = cagents::chat::now_ms().unwrap_or_default();
    let rows = providers
        .iter()
        .map(|status| {
            let checked = status
                .last_checked_at
                .map(|stamp| format::relative_time(stamp, now))
                .unwrap_or_else(|| "never".to_owned());
            let result = match status.last_result {
                None => "-",
                Some(ProviderUpdateResult::Updated) => "updated",
                Some(ProviderUpdateResult::Current) => "up to date",
                Some(ProviderUpdateResult::Skipped) => "skipped",
                Some(ProviderUpdateResult::Failed) => "failed",
                Some(ProviderUpdateResult::Deferred) => "deferred",
            };
            [
                status.provider.executable().to_owned(),
                status.version.as_deref().unwrap_or("-").to_owned(),
                status.install_method.label().to_owned(),
                checked,
                result.to_owned(),
                status.error.as_deref().unwrap_or("-").to_owned(),
            ]
        })
        .collect();
    let human = format::table(
        [
            "Provider",
            "Version",
            "Install method",
            "Last check",
            "Result",
            "Details",
        ],
        rows,
        "No providers found.",
    );
    let providers =
        serde_json::to_value(providers).map_err(|error| AppError::new("provider_status", error))?;
    Ok(CommandOutput {
        command,
        data: json!({"providers": providers}),
        human,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::account::provider_install::ProviderInstallMethod;
    use cagents::agent::Provider;

    #[test]
    fn maintenance_commands_require_a_provider() {
        for command in ["manage", "update", "storage"] {
            assert!(Cli::try_parse_from(["cagents", "provider", command, "Claude"]).is_ok());
            assert!(Cli::try_parse_from(["cagents", "provider", command]).is_err());
            assert!(Cli::try_parse_from(["cagents", "provider", command, "unknown"]).is_err());
        }
    }

    #[test]
    fn maintenance_failures_and_deferrals_keep_status_details() {
        for (result, outcome, code) in [
            (ProviderUpdateResult::Failed, "failed", 4),
            (ProviderUpdateResult::Deferred, "pending", 3),
        ] {
            let status = ProviderStatus {
                provider: Provider::Claude,
                executable: Some(PathBuf::from("/fixture/claude")),
                resolved_executable: None,
                version: Some("1.2.3".into()),
                install_method: ProviderInstallMethod::CagentsManaged,
                last_checked_at: Some(7),
                last_result: Some(result),
                error: Some("The existing installation remains available".into()),
            };
            let report = maintenance_output("provider.update", &[status]).unwrap();
            assert_eq!(report.exit_code(), ExitCode::from(code));
            assert_eq!(report.data["outcome"], outcome);
            assert_eq!(report.data["providers"][0]["version"], "1.2.3");
            assert!(
                report
                    .human
                    .contains("The existing installation remains available")
            );
        }
    }
}
