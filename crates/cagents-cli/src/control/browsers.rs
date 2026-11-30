//! `cagents browser`: the browser panes an agent session opens beside its
//! own. The daemon scopes every request to the calling session's lineage, so
//! this connects with its authority even to list.
use super::*;
use cagents::{
    browser_agent::{BrowserControl, BrowserPane, Reply, Request},
    model::BrowserId,
};

pub(super) fn execute(
    command: BrowserCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    let mut client = context.connect(true)?;
    match command {
        BrowserCommand::Open { url } => {
            let url = url
                .as_deref()
                .map(|input| {
                    cagents::location::navigation_url(input).map_err(|error| {
                        AppError::new(
                            "invalid_url",
                            format!("{input:?} is not an address: {error}"),
                        )
                    })
                })
                .transpose()?;
            let pane = match client
                .browser(Request::Open {
                    url,
                    operation: uuid::Uuid::new_v4(),
                })
                .map_err(refusal)?
            {
                Reply::Opened(pane) => pane,
                reply => return Err(unexpected(reply)),
            };
            Ok(CommandOutput {
                command: "browser.open",
                human: format!(
                    "Opened browser pane {} at {}, right of your pane. Close it with `cagents browser close {}`.",
                    pane.browser,
                    pane.url,
                    short(pane.browser)
                ),
                data: json!({ "browser": pane }),
            })
        }
        BrowserCommand::List => {
            let panes = list(&mut client)?;
            Ok(CommandOutput {
                command: "browser.list",
                human: list_lines(&panes),
                data: json!({ "browsers": panes }),
            })
        }
        BrowserCommand::Close { id } => {
            let browser = resolve(&mut client, &id)?;
            let pane = match client
                .browser(Request::Close { browser })
                .map_err(refusal)?
            {
                Reply::Closed(pane) => pane,
                reply => return Err(unexpected(reply)),
            };
            Ok(CommandOutput {
                command: "browser.close",
                human: format!("Closed browser pane {} ({}).", pane.browser, pane.url),
                data: json!({ "browser": pane }),
            })
        }
    }
}

fn list(client: &mut ControlClient) -> Result<Vec<BrowserPane>, AppError> {
    match client.browser(Request::List).map_err(refusal)? {
        Reply::Listed(panes) => Ok(panes),
        reply => Err(unexpected(reply)),
    }
}

/// The pane `id` names: a full browser ID, or a prefix of only one of the
/// panes the caller may close.
fn resolve(client: &mut ControlClient, id: &str) -> Result<BrowserId, AppError> {
    let id = id.trim().to_ascii_lowercase();
    if let Ok(browser) = id.parse() {
        return Ok(browser);
    }
    if id.is_empty() {
        return Err(AppError::new("not_found", "The browser ID is empty"));
    }
    let panes = list(client)?;
    let mut matches = panes
        .iter()
        .filter(|pane| pane.browser.to_string().starts_with(&id));
    match (matches.next(), matches.next()) {
        (Some(pane), None) => Ok(pane.browser),
        (Some(_), Some(_)) => Err(AppError::new(
            "ambiguous",
            "More than one browser pane starts with that; use more of its ID",
        )),
        (None, _) => Err(AppError::new(
            "not_found",
            format!(
                "No browser pane of yours starts with {id:?}. `cagents browser list` lists them"
            ),
        )),
    }
}

fn list_lines(panes: &[BrowserPane]) -> String {
    if panes.is_empty() {
        return "No browser panes. Open one with `cagents browser open URL`.".into();
    }
    panes
        .iter()
        .map(|pane| {
            let control = match pane.control {
                BrowserControl::Agent => format!("{}'s", pane.owner),
                BrowserControl::Person => format!("taken over by the person from {}", pane.owner),
                BrowserControl::Ended => format!("the person's; {} closed", pane.owner),
            };
            format!(
                "{}  {}  {}  ({control})",
                short(pane.browser),
                pane.url,
                pane.title
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first eight characters, which `browser close` accepts while they name
/// one pane.
fn short(browser: BrowserId) -> String {
    browser.to_string()[..8].to_owned()
}

/// The daemon's refusal says what to do instead; keep it as its sentence.
fn refusal(error: ControlError) -> AppError {
    match error {
        ControlError::Remote {
            code: code @ (ProtocolErrorCode::PermissionDenied | ProtocolErrorCode::InvalidRequest),
            message,
            ..
        } => AppError::new(
            if code == ProtocolErrorCode::PermissionDenied {
                "permission_denied"
            } else {
                "invalid_target"
            },
            message,
        ),
        error => protocol_error(error),
    }
}

fn unexpected(reply: Reply) -> AppError {
    AppError::new(
        "protocol",
        format!("The daemon answered a browser request with {reply:?}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{agent_execution::Lineage, model::CardId, workspace_model::views::Scope};

    fn pane(control: BrowserControl) -> BrowserPane {
        BrowserPane {
            pane: CardId::new(),
            browser: BrowserId::new(),
            scope: Scope::Channel(ChannelId::new()),
            url: "https://example.com/".parse().unwrap(),
            title: "Example".into(),
            control,
            owner: "scout".into(),
            lineage: Lineage(TerminalId::new()),
        }
    }

    #[test]
    fn the_list_says_who_controls_each_pane() {
        assert_eq!(
            list_lines(&[]),
            "No browser panes. Open one with `cagents browser open URL`."
        );
        let panes = [pane(BrowserControl::Agent), pane(BrowserControl::Person)];
        let lines = list_lines(&panes);
        let lines = lines.lines().collect::<Vec<_>>();
        assert_eq!(
            lines[0],
            format!(
                "{}  https://example.com/  Example  (scout's)",
                short(panes[0].browser)
            )
        );
        assert!(lines[1].ends_with("(taken over by the person from scout)"));
    }

    /// A daemon from before browser panes refuses the connection by its
    /// protocol, which the command reports as a daemon to update.
    #[test]
    fn an_older_daemon_is_reported_as_one_to_update() {
        let context = ProjectChannelContext {
            authority: Authority::session("browser-scope".into()),
            no_start: false,
        };
        let error = context
            .connect_with(
                true,
                || Ok("/nonexistent/cagents.sock".into()),
                || panic!("a scoped caller starts no daemon"),
                |_| {
                    Err(ControlError::UnsupportedVersion {
                        actual: PROTOCOL_VERSION - 1,
                    })
                },
            )
            .expect_err("an older daemon refuses the connection");
        assert_eq!(error.kind, "daemon_incompatible");
        assert!(
            error
                .message
                .starts_with("The running cagents daemon is older than this cagents command")
                && error.message.contains("Restart cagents"),
            "{}",
            error.message
        );
    }
}
