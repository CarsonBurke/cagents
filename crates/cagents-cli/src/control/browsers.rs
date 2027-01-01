//! `cagents browser`: the browser panes an agent session opens beside its
//! own. The daemon scopes every request to the calling session's lineage, so
//! this connects with its authority even to list.
use super::*;
use cagents::{
    browser_agent::{BrowserControl, BrowserPane, Reply, Request},
    model::{BrowserId, id_prefix},
};

pub(super) fn execute(
    command: BrowserCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    let mut client = context.connect(true)?;
    let agent = context.authority.token().is_some();
    match command {
        BrowserCommand::Open { url } => {
            let url = url.as_deref().map(address).transpose()?;
            let pane = match client
                .browser_awaiting_approval(Request::Open {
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
                    "Opened browser pane {} at {}, right of your pane. Close it with `{} browser close {}`.",
                    pane.browser,
                    pane.url,
                    format::program(),
                    short(pane.browser)
                ),
                data: json!({ "browser": pane }),
            })
        }
        BrowserCommand::List => {
            let panes = list(&mut client)?;
            Ok(CommandOutput {
                command: "browser.list",
                human: list_lines(&panes, agent),
                data: json!({ "browsers": panes }),
            })
        }
        BrowserCommand::Close { id } => {
            let browser = resolve(&mut client, &id)?;
            let pane = match client
                .browser_awaiting_approval(Request::Close { browser })
                .map_err(refusal)?
            {
                Reply::Closed(pane) => pane,
                reply => return Err(unexpected(reply)),
            };
            Ok(CommandOutput {
                command: "browser.close",
                human: match pane.control {
                    BrowserControl::Agent => {
                        format!("Closed browser pane {} ({}).", pane.browser, pane.url)
                    }
                    _ => format!("Closed browser pane {}.", pane.browser),
                },
                data: json!({ "browser": pane }),
            })
        }
        BrowserCommand::Endpoint => {
            let url = match client
                .browser_awaiting_approval(Request::Endpoint)
                .map_err(refusal)?
            {
                Reply::Endpoint(url) => url,
                reply => return Err(unexpected(reply)),
            };
            // Printed alone, so `BU_CDP_WS=$(cagents browser endpoint)` works.
            Ok(CommandOutput {
                command: "browser.endpoint",
                human: url.clone(),
                data: json!({ "url": url }),
            })
        }
    }
}

/// The address `input` names for a new pane: a local file's, when it is a
/// path, as `./report.html` or `/tmp/report.html`, or the name of a file in
/// the current directory; otherwise what the address bar makes of it.
fn address(input: &str) -> Result<url::Url, AppError> {
    let here = std::env::current_dir().map_err(|error| {
        AppError::new(
            "invalid_url",
            format!("Could not read the current directory: {error}"),
        )
    })?;
    address_from(input, &here)
}

/// [`address`], with relative paths taken from `here`.
fn address_from(input: &str, here: &Path) -> Result<url::Url, AppError> {
    let input = input.trim();
    let written = input.starts_with('/')
        || input.starts_with("./")
        || input.starts_with("../")
        || matches!(input, "." | "..");
    let path = here.join(input);
    if written || (!input.contains(':') && path.is_file()) {
        if !path.exists() {
            return Err(AppError::new(
                "not_found",
                format!("No file or directory at {}", path.display()),
            ));
        }
        // Chromium resolves `..` in a file address as a path would, so the
        // address names the same file.
        return url::Url::from_file_path(&path).map_err(|()| {
            AppError::new(
                "invalid_url",
                format!("{} has no file: address", path.display()),
            )
        });
    }
    cagents::location::navigation_url(input).map_err(|error| {
        AppError::new(
            "invalid_url",
            format!("{input:?} is not an address: {error}"),
        )
    })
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
    find(&list(client)?, &id)
}

/// The one of `panes` whose ID starts with `id`.
fn find(panes: &[BrowserPane], id: &str) -> Result<BrowserId, AppError> {
    let prefix = id_prefix(id);
    let mut matches = panes.iter().filter(|pane| {
        prefix
            .as_deref()
            .is_some_and(|prefix| pane.browser.to_string().starts_with(prefix))
    });
    match (matches.next(), matches.next()) {
        (Some(pane), None) => Ok(pane.browser),
        (Some(_), Some(_)) => Err(AppError::new(
            "ambiguous",
            "More than one browser pane starts with that; use more of its ID",
        )),
        (None, _) => Err(AppError::new(
            "not_found",
            format!(
                "No browser pane of yours goes by {id:?}. `{} browser list` lists them",
                format::program()
            ),
        )),
    }
}

/// The panes, one per line; an agent session, `agent`, is told how to open
/// one when it has none.
fn list_lines(panes: &[BrowserPane], agent: bool) -> String {
    if panes.is_empty() {
        return if agent {
            format!(
                "No browser panes. Open one with `{} browser open URL`.",
                format::program()
            )
        } else {
            "No agent browser panes are open.".into()
        };
    }
    panes
        .iter()
        .map(|pane| {
            let browser = short(pane.browser);
            let owner = format::visible(&pane.owner);
            match pane.control {
                BrowserControl::Agent => format!(
                    "{browser}  {}  {}  ({owner}'s)",
                    pane.url,
                    format::visible(&pane.title)
                ),
                // The daemon doesn't say what the person's page shows.
                BrowserControl::Person => {
                    format!("{browser}  (taken over by the person from {owner})")
                }
                BrowserControl::Ended => {
                    format!("{browser}  (the person's; {owner} closed)")
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first eight characters, which `browser close` accepts while they name
/// one pane.
fn short(browser: BrowserId) -> String {
    browser.to_string()[..8].to_owned()
}

/// The daemon's refusal says what to do instead; keep it as its sentence,
/// with the kind its beginning names. A limit is retryable once a pane
/// closes.
fn refusal(error: ControlError) -> AppError {
    match error {
        ControlError::Remote {
            code: code @ (ProtocolErrorCode::PermissionDenied | ProtocolErrorCode::InvalidRequest),
            message,
            ..
        } => {
            let kind = cagents::browser_agent::refusals::kind(&message).unwrap_or(
                if code == ProtocolErrorCode::PermissionDenied {
                    "permission_denied"
                } else {
                    "invalid_target"
                },
            );
            AppError {
                kind,
                message,
                details: Some(json!({ "code": code, "retryable": kind == "limit_reached" })),
            }
        }
        error => protocol_error(error),
    }
}

fn unexpected(reply: Reply) -> AppError {
    AppError::new(
        "protocol",
        format!("The background service answered a browser request with {reply:?}"),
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
    fn a_pane_opens_a_local_file_by_its_path() {
        let here = tempfile::tempdir().unwrap();
        let here = here.path();
        std::fs::create_dir(here.join("out")).unwrap();
        std::fs::write(here.join("report.html"), "<h1>Report</h1>").unwrap();
        std::fs::write(here.join("out/chart.html"), "<h1>Chart</h1>").unwrap();
        let file = |path: &str| url::Url::from_file_path(here.join(path)).unwrap();
        let opened = |input: &str| address_from(input, here).unwrap();

        assert_eq!(opened("report.html"), file("report.html"));
        assert_eq!(opened("./out/chart.html"), file("./out/chart.html"));
        assert_eq!(opened(" out/chart.html "), file("out/chart.html"));
        assert_eq!(opened("./out"), file("./out"));
        let absolute = here.join("report.html");
        assert_eq!(
            opened(absolute.to_str().unwrap()),
            url::Url::from_file_path(&absolute).unwrap()
        );
        // A name that is no file here is an address, and a written path
        // must exist.
        assert_eq!(opened("docs.rs").as_str(), "https://docs.rs/");
        assert_eq!(opened("out").as_str(), "https://duckduckgo.com/?q=out");
        assert_eq!(opened("localhost:3000").as_str(), "http://localhost:3000/");
        assert_eq!(
            opened("file:///tmp/report.html").as_str(),
            "file:///tmp/report.html"
        );
        assert_eq!(
            address_from("./missing.html", here).unwrap_err().kind,
            "not_found"
        );
    }

    #[test]
    fn a_pane_is_found_by_four_or_more_characters_of_its_id() {
        let mut first = pane(BrowserControl::Agent);
        first.browser = "1a2b3c4d-0000-4000-8000-000000000001".parse().unwrap();
        let mut second = pane(BrowserControl::Agent);
        second.browser = "1a2b9999-0000-4000-8000-000000000002".parse().unwrap();
        let panes = [first, second];
        for id in ["1a2b3", short(panes[0].browser).as_str()] {
            assert_eq!(find(&panes, id).unwrap(), panes[0].browser, "{id}");
        }
        assert_eq!(find(&panes, "1a2b").unwrap_err().kind, "ambiguous");
        // One pane's ID starts with it, but it is too little to mean that pane.
        for id in ["1", "1a2"] {
            assert_eq!(find(&panes[..1], id).unwrap_err().kind, "not_found");
        }
    }

    #[test]
    fn the_list_says_who_controls_each_pane() {
        assert_eq!(
            list_lines(&[], true),
            "No browser panes. Open one with `cagents browser open URL`."
        );
        assert_eq!(list_lines(&[], false), "No agent browser panes are open.");
        let panes = [pane(BrowserControl::Agent), pane(BrowserControl::Person)];
        let lines = list_lines(&panes, true);
        let lines = lines.lines().collect::<Vec<_>>();
        assert_eq!(
            lines[0],
            format!(
                "{}  https://example.com/  Example  (scout's)",
                short(panes[0].browser)
            )
        );
        // What the person's page shows is theirs; the daemon leaves it out.
        assert_eq!(
            lines[1],
            format!(
                "{}  (taken over by the person from scout)",
                short(panes[1].browser)
            )
        );
    }

    #[test]
    fn hints_name_the_device_the_panes_are_on() {
        crate::control::tests::on_a_named_device(|| {
            let empty = list_lines(&[], true);
            assert!(
                empty.contains("`cagents --device local browser open URL`"),
                "{empty}"
            );
            let missing = find(&[], "1a2b").unwrap_err().message;
            assert!(
                missing.contains("`cagents --device local browser list`"),
                "{missing}"
            );
        });
    }

    #[test]
    fn a_page_title_takes_one_line() {
        let mut page = pane(BrowserControl::Agent);
        page.title = "Release\nnotes\t 1.2".into();
        assert_eq!(
            list_lines(&[page.clone()], true),
            format!(
                "{}  https://example.com/  Release notes 1.2  (scout's)",
                short(page.browser)
            )
        );
    }

    /// Each refusal is reported with the kind its beginning names.
    #[test]
    fn refusals_name_their_kind() {
        use cagents::browser_agent::refusals;
        let kind = |code, message: &str| {
            refusal(ControlError::Remote {
                code,
                message: message.into(),
                retryable: false,
            })
        };
        let limit = kind(
            ProtocolErrorCode::InvalidRequest,
            &format!(
                "{}this session already has 8 browser panes open",
                refusals::LIMIT
            ),
        );
        assert_eq!(limit.kind, "limit_reached");
        assert_eq!(limit.details.unwrap()["retryable"], true);
        for (message, expected) in [
            (refusals::SESSION_CLOSED.to_owned(), "refused"),
            (format!("{}, so ...", refusals::NO_SESSION_PANE), "refused"),
            (format!("{}0b5a: it closed", refusals::UNKNOWN), "not_found"),
            (format!("{}0b5a", refusals::CLOSED_BY_PERSON), "not_found"),
            (
                "An agent's browser pane opens http".into(),
                "invalid_target",
            ),
        ] {
            let error = kind(ProtocolErrorCode::InvalidRequest, &message);
            assert_eq!(error.kind, expected, "{message}");
            assert_eq!(error.message, message);
        }
        assert_eq!(
            kind(
                ProtocolErrorCode::PermissionDenied,
                "belongs to another session"
            )
            .kind,
            "permission_denied"
        );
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
            error.message.starts_with(
                "The running cagents background service is older than this cagents command"
            ),
            "{}",
            error.message
        );
    }
}
