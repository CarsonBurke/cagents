//! Browser panes that agent sessions open, list, close and the person hands
//! over: see [`crate::browser_agent`] for the rules.
//!
//! An open is a view edit, the `Insert` a window's own new pane sends, placed
//! directly right of the pane showing the calling session. Its guard checks
//! the limits and records the owner in the edit's transaction, so the pane
//! and its record commit together or not at all. Closing removes the pane the
//! same way a window does, and the record goes with it. A hand-over changes
//! only the record, and tells the lineage through its mailbox.
use super::{
    Registry, edit_then_guarded,
    pane_move::{ATTEMPTS, default_pane_width, shows},
    snapshot, unavailable,
};
use crate::{
    agent_execution::{
        Lineage,
        mailbox::{Message, Party, State},
    },
    browser_agent::{
        BLANK_PAGE, BrowserControl, BrowserPane, Reply, Request, initial_title, refused_url,
    },
    host::{
        agent_execution::{self as execution, terminals},
        model::browser_owners::{Opening, Owner},
        state::{ClientId, SharedHost},
    },
    model::{BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    workspace_model::{
        ModelEdit, WorkspaceModel,
        views::{Change, Pane, View},
    },
};
use url::Url;

pub(in crate::host) fn browser(
    host: &SharedHost,
    origin: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    let caller = terminals::agent_session(host, origin)?;
    match request {
        Request::Open { url, operation } => {
            let Some((lineage, session)) = caller else {
                return Err(refused(
                    "People open pages from the app. `cagents browser open` opens a pane for the agent session it runs in",
                ));
            };
            let session =
                session.ok_or_else(|| refused("Only a live agent session opens a browser pane"))?;
            let url = match url {
                Some(url) => url,
                None => BLANK_PAGE.parse().expect("the blank page is a URL"),
            };
            open(
                host,
                origin,
                Beside::Session(lineage, session),
                url,
                operation,
            )
            .map(Reply::Opened)
        }
        Request::Popup {
            opener,
            url,
            operation,
        } => {
            if caller.is_some() {
                return Err(refused("Only the person's window opens a popup"));
            }
            open(host, origin, Beside::Opener(opener), url, operation).map(Reply::Opened)
        }
        Request::List => list(host, caller.map(|(lineage, _)| lineage)).map(Reply::Listed),
        Request::Close { browser } => {
            close(host, origin, caller.map(|(lineage, _)| lineage), browser).map(Reply::Closed)
        }
        Request::SetControl { browser, control } => {
            if caller.is_some() {
                return Err(refused("Only the person hands a browser pane over"));
            }
            set_control(host, browser, control).map(Reply::Controlled)
        }
    }
}

/// Where a new pane opens and whose it is.
#[derive(Clone, Copy)]
enum Beside {
    /// An agent session's own pane, for its lineage.
    Session(Lineage, crate::model::TerminalId),
    /// The agent pane a popup came from, for the same lineage and control.
    Opener(BrowserId),
}

fn open(
    host: &SharedHost,
    origin: ClientId,
    beside: Beside,
    url: Url,
    operation: uuid::Uuid,
) -> Result<BrowserPane, ProtocolError> {
    if let Some(refusal) = refused_url(&url) {
        return Err(refused(refusal));
    }
    // A retried request reports the pane it opened.
    if let Some(owner) = with_registry(host, |registry| registry.browser_opened_by(operation))? {
        // Only to the session that sent it: another's operation describes
        // nothing of its pane.
        if let Beside::Session(lineage, _) = beside
            && owner.agent.lineage != lineage
        {
            return Err(refused("That operation already opened another pane"));
        }
        return describe(&snapshot(host, None)?, &owner)
            .ok_or_else(|| refused("That browser pane was closed"));
    }
    let browser = BrowserId::new();
    let id = CardId::new();
    let mut conflicts = 0;
    loop {
        let model = snapshot(host, None)?;
        let (view, index, owner) = match &beside {
            Beside::Session(lineage, session) => {
                let (view, index) = locate(&model, |pane| shows(pane, *session)).ok_or_else(|| {
                    refused(
                        "Your session has no saved pane in a channel yet, so a browser pane has nowhere to open beside it. Ask the person to open your session in a window",
                    )
                })?;
                let name = identity(host, *lineage, &view.panes[index])?;
                (view, index, (*lineage, name, BrowserControl::Agent))
            }
            Beside::Opener(opener) => {
                let found = with_registry(host, |registry| registry.browser_owner(*opener))?
                    .filter(|owner| owner.agent.control != BrowserControl::Ended);
                let Some(found) = found else {
                    return Err(refused(format!(
                        "Browser pane {opener} is no agent's; open the popup as an ordinary page"
                    )));
                };
                let (view, index) = locate(&model, |pane| pane.id == found.pane)
                    .ok_or_else(|| refused(format!("Browser pane {opener} is closed")))?;
                (
                    view,
                    index,
                    (found.agent.lineage, found.agent.name, found.agent.control),
                )
            }
        };
        let (lineage, name, control) = owner;
        let pane = Pane {
            id,
            title: initial_title(&url),
            user_title: None,
            pending_terminal_start: false,
            width_fraction: default_pane_width(),
            // The daemon holds no live page, so the pane claims only its URL
            // until the window that shows it reports more.
            kind: CardKind::Browser(BrowserSession {
                id: browser,
                current_url: url.clone(),
                history: vec![url.clone()],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: BrowserRestoreFidelity::UrlOnly,
            }),
            scope: None,
        };
        let edit = ModelEdit::ChangeView {
            scope: view.scope.clone(),
            expected_revision: view.revision,
            operation,
            change: Change::Insert {
                pane,
                before: view.panes.get(index + 1).map(|pane| pane.id),
            },
        };
        let opening = Opening {
            browser,
            pane: id,
            lineage,
            name: &name,
            control,
            operation,
            opener: match beside {
                Beside::Opener(opener) => Some(opener),
                Beside::Session(..) => None,
            },
        };
        let opened = edit_then_guarded(
            host,
            origin,
            edit,
            None,
            |seen, db| {
                if seen {
                    return Ok(());
                }
                Registry::guard_browser_open(db, &opening)
            },
            |registry, _| {
                Ok((
                    registry.browser_opened_by(operation).map_err(unavailable)?,
                    registry.model().map_err(unavailable)?,
                ))
            },
        );
        let (owner, model) = match opened {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
                continue;
            }
            result => result?.1,
        };
        return owner
            .and_then(|owner| describe(&model, &owner))
            .ok_or_else(|| refused("The browser pane closed as it opened"));
    }
}

/// What the pane's indicator calls the lineage: its agent's name, or the
/// title of the pane showing its session.
fn identity(host: &SharedHost, lineage: Lineage, session: &Pane) -> Result<String, ProtocolError> {
    let agent = with_execution(host, |registry| registry.lineage_agent(lineage))?;
    let shown = session
        .user_title
        .as_deref()
        .unwrap_or(&session.title)
        .trim();
    Ok(agent
        .and_then(|agent| agent.name)
        .or_else(|| (!shown.is_empty()).then(|| shown.to_owned()))
        .unwrap_or_else(|| "an agent".into()))
}

fn list(host: &SharedHost, caller: Option<Lineage>) -> Result<Vec<BrowserPane>, ProtocolError> {
    let owners = with_registry(host, |registry| registry.browser_owners())?;
    let owners = match caller {
        None => owners,
        Some(lineage) => {
            let lineages = with_execution(host, |registry| {
                terminals::browser_lineages(registry, lineage)
            })?;
            owners
                .into_iter()
                .filter(|owner| {
                    owner.agent.control != BrowserControl::Ended
                        && lineages.contains(&owner.agent.lineage)
                })
                .collect()
        }
    };
    let model = snapshot(host, None)?;
    Ok(owners
        .iter()
        .filter_map(|owner| describe(&model, owner))
        .collect())
}

fn close(
    host: &SharedHost,
    origin: ClientId,
    caller: Option<Lineage>,
    browser: BrowserId,
) -> Result<BrowserPane, ProtocolError> {
    let mut conflicts = 0;
    loop {
        let Some(owner) = with_registry(host, |registry| registry.browser_owner(browser))? else {
            return closed_before(host, caller, browser);
        };
        if let Some(lineage) = caller {
            authorize(host, lineage, &owner)?;
        }
        let model = snapshot(host, None)?;
        let (view, index) =
            locate(&model, |pane| pane.id == owner.pane).ok_or_else(|| unknown(browser))?;
        let closing = describe(&model, &owner).ok_or_else(|| unknown(browser))?;
        let edit = ModelEdit::ChangeView {
            scope: view.scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Remove {
                id: view.panes[index].id,
            },
        };
        // Closed under the control it was authorized at: a hand-over
        // meanwhile reads it again.
        match edit_then_guarded(
            host,
            origin,
            edit,
            None,
            |_, db| Registry::guard_browser_close(db, &closing),
            |_, _| Ok(()),
        ) {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
            }
            result => return result.map(|_| closing),
        }
    }
}

/// A close of a pane `cagents browser close` already closed, as a retry
/// sends it: the pane as it closed, to whoever could have closed it.
fn closed_before(
    host: &SharedHost,
    caller: Option<Lineage>,
    browser: BrowserId,
) -> Result<BrowserPane, ProtocolError> {
    let closed = with_registry(host, |registry| registry.browser_closed(browser))?;
    let Some(closed) = closed else {
        return Err(unknown(browser));
    };
    if let Some(lineage) = caller {
        let lineages = with_execution(host, |registry| {
            terminals::browser_lineages(registry, lineage)
        })?;
        if !lineages.contains(&closed.lineage) {
            return Err(unknown(browser));
        }
    }
    Ok(closed)
}

/// Refuses an agent's close of a pane it does not control now.
fn authorize(host: &SharedHost, lineage: Lineage, owner: &Owner) -> Result<(), ProtocolError> {
    let browser = owner.agent.browser;
    let lineages = with_execution(host, |registry| {
        terminals::browser_lineages(registry, lineage)
    })?;
    if !lineages.contains(&owner.agent.lineage) {
        return Err(denied(format!(
            "Browser pane {browser} belongs to another session. An agent closes only the panes it and the agents it started opened"
        )));
    }
    match owner.agent.control {
        BrowserControl::Agent => Ok(()),
        BrowserControl::Person => Err(denied(format!(
            "The person took over browser pane {browser}; leave it to them until they return it"
        ))),
        BrowserControl::Ended => Err(denied(format!(
            "Browser pane {browser} is the person's now that the session that opened it closed"
        ))),
    }
}

fn set_control(
    host: &SharedHost,
    browser: BrowserId,
    control: BrowserControl,
) -> Result<BrowserPane, ProtocolError> {
    if control == BrowserControl::Ended {
        return Err(refused(
            "A browser pane ends when the session that opened it closes; take it over or return it instead",
        ));
    }
    let registry = execution::registry(host).map_err(unavailable)?;
    let before = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set_browser_control(browser, control)
        .map_err(unavailable)?
        .ok_or_else(|| unknown(browser))?;
    if before.agent.control == BrowserControl::Ended {
        return Err(refused(format!(
            "The session that opened browser pane {browser} closed, so it is yours for good"
        )));
    }
    let model = snapshot(host, None)?;
    let mut after = before.clone();
    after.agent.control = control;
    let pane = describe(&model, &after).ok_or_else(|| unknown(browser))?;
    if before.agent.control != control {
        let body = match control {
            BrowserControl::Person => format!(
                "The person took over browser pane {browser} ({}). Leave it alone until they return it.",
                pane.url
            ),
            _ => format!("The person returned browser pane {browser} to you."),
        };
        let now = crate::chat::now_ms().unwrap_or(0);
        let notice = Message {
            id: crate::model::MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(before.agent.lineage),
                session: None,
                title: None,
            },
            reply_to: None,
            body,
            wait_until_ms: None,
            state: State::Pending,
            created_ms: now,
        };
        if let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .post_message(&notice)
        {
            // The hand-over stands; the agent finds it in `cagents browser list`.
            tracing::warn!(%error, %browser, "Could not tell the agent about a browser hand-over");
        }
        // Publishes the new control and wakes the courier for the notice.
        execution::announce(host, &registry);
    }
    Ok(pane)
}

/// The view holding the first pane that `matches`, and its index there.
fn locate(model: &WorkspaceModel, matches: impl Fn(&Pane) -> bool) -> Option<(&View, usize)> {
    model.views.iter().find_map(|view| {
        view.panes
            .iter()
            .position(&matches)
            .map(|index| (view, index))
    })
}

/// `owner`'s pane as `model` shows it, if it is still open.
fn describe(model: &WorkspaceModel, owner: &Owner) -> Option<BrowserPane> {
    let (view, index) = locate(model, |pane| pane.id == owner.pane)?;
    let pane = &view.panes[index];
    let CardKind::Browser(session) = &pane.kind else {
        return None;
    };
    Some(BrowserPane {
        pane: pane.id,
        browser: owner.agent.browser,
        scope: view.scope.clone(),
        url: session.current_url.clone(),
        title: pane
            .user_title
            .clone()
            .unwrap_or_else(|| pane.title.clone()),
        control: owner.agent.control,
        owner: owner.agent.name.clone(),
        lineage: owner.agent.lineage,
    })
}

fn with_registry<T>(
    host: &SharedHost,
    read: impl FnOnce(&Registry) -> Result<T, String>,
) -> Result<T, ProtocolError> {
    let writer = super::writer(host)?;
    let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    read(&registry).map_err(unavailable)
}

fn with_execution<T>(
    host: &SharedHost,
    read: impl FnOnce(&Registry) -> Result<T, String>,
) -> Result<T, ProtocolError> {
    let registry = execution::registry(host).map_err(unavailable)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    read(&registry).map_err(unavailable)
}

fn unknown(browser: BrowserId) -> ProtocolError {
    refused(format!(
        "No open agent browser pane {browser}: it closed, or no agent opened it. `cagents browser list` lists yours"
    ))
}

fn refused(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

fn denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}
