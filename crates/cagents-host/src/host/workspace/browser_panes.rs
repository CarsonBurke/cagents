//! Browser panes that agent sessions open, list, close and the person hands
//! over: see [`crate::browser_agent`] for the rules.
//!
//! An open is a view edit, the `Insert` a window's own new pane sends, placed
//! right of the pane showing the calling session, after the lineage's panes
//! already beside it, so successive opens read left to right. Its guard
//! checks the limits and records the owner in the edit's transaction, so the
//! pane and its record commit together or not at all. Closing removes the
//! pane the same way a window does, and the record goes with it. A hand-over
//! changes only the record. It sends the lineage no message: a message to a
//! chat agent starts a turn, and the agent learns of the hand-over from
//! `cagents browser list` and from the refusal of a close or move.
use super::{
    Registry, edit_then_guarded,
    pane_move::{ATTEMPTS, default_pane_width, shows},
    snapshot, unavailable,
};
use crate::{
    agent_execution::Lineage,
    browser_agent::{
        BLANK_PAGE, BrowserControl, BrowserPane, Reply, Request, initial_title, refusals,
        refused_opening,
    },
    host::{
        agent_execution::{self as execution, terminals},
        browser_cdp,
        model::browser_owners::{Closed, Closer, Opening, Owner},
        state::{ClientId, SharedHost},
    },
    model::{BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    workspace_model::{
        ModelEdit, WorkspaceModel,
        views::{Change, Pane, Scope, View},
    },
};
use url::Url;

#[cfg(test)]
thread_local! {
    static BEFORE_EDIT: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `hook` on this thread before each edit an open or a close commits,
/// as a window's edit arriving between the read and the edit would; `None`
/// removes it.
#[cfg(test)]
pub(in crate::host) fn before_browser_edit(hook: Option<Box<dyn FnMut()>>) {
    BEFORE_EDIT.with(|slot| *slot.borrow_mut() = hook);
}

fn edit_hook() {
    #[cfg(test)]
    {
        let hook = BEFORE_EDIT.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook();
            BEFORE_EDIT.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }
}

pub(in crate::host) fn browser(
    host: &SharedHost,
    origin: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    browser_with_approval(host, origin, request, None)
}

pub(in crate::host) fn browser_with_approval(
    host: &SharedHost,
    origin: ClientId,
    request: Request,
    sandbox_approval: Option<uuid::Uuid>,
) -> Result<Reply, ProtocolError> {
    let caller = terminals::agent_session(host, origin)?;
    match request {
        Request::Open { url, operation } => {
            let Some((lineage, session)) = caller else {
                return Err(refused(
                    "People open pages from the app. `cagents browser open` opens a pane for the agent session it runs in",
                ));
            };
            let session = session.ok_or_else(|| refused(refusals::SESSION_CLOSED))?;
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
        // The window hands its socket over with the request, which the
        // connection's handler takes before this would see it.
        Request::Relay => Err(refused(
            "A browser relay is handed over with its socket, from the person's window",
        )),
        Request::Endpoint => {
            // Its connections are admitted by asking Linux whose they are.
            if !cfg!(target_os = "linux") {
                return Err(refused(
                    "Driving browser panes over CDP isn't available on macOS yet",
                ));
            }
            let grant = match caller {
                Some((lineage, session)) => browser_cdp::Grant::Lineage {
                    lineage,
                    session,
                    approval: sandbox_approval,
                },
                None => browser_cdp::Grant::Person,
            };
            let authority = caller.and_then(|_| host.client_standing().authority(origin));
            browser_cdp::mint(host, grant, authority)
                .map(Reply::Endpoint)
                .map_err(unavailable)
        }
    }
}

/// Opens a pane at `url` beside `session` for `lineage`, as
/// `Target.createTarget` asks, answering the pane's browser.
pub(in crate::host) fn open_browser_for(
    host: &SharedHost,
    lineage: Lineage,
    session: crate::model::TerminalId,
    url: Url,
) -> Result<BrowserId, String> {
    // No window applied the edit, so every window learns of it.
    let origin = super::super::agent_execution::EXECUTION_CLIENT;
    open(
        host,
        origin,
        Beside::Session(lineage, session),
        url,
        uuid::Uuid::new_v4(),
    )
    .map(|pane| pane.browser)
    .map_err(|error| error.message)
}

/// Closes `browser` as `lineage` would, or as the person, as
/// `Target.closeTarget` asks.
pub(in crate::host) fn close_browser_for(
    host: &SharedHost,
    lineage: Option<Lineage>,
    browser: BrowserId,
) -> Result<(), String> {
    let origin = super::super::agent_execution::EXECUTION_CLIENT;
    close(host, origin, lineage, browser)
        .map(|_| ())
        .map_err(|error| error.message)
}

/// Every agent pane the model lists, and who controls it.
pub(in crate::host) fn browser_agents(
    host: &SharedHost,
) -> Result<Vec<crate::browser_agent::BrowserAgent>, ProtocolError> {
    with_registry(host, |registry| {
        registry
            .browser_owners()
            .map(|owners| owners.into_iter().map(|owner| owner.agent).collect())
    })
}

/// Whether a session of `lineage` still lives, as its panes' ending reads
/// it.
pub(in crate::host) fn lineage_live(
    host: &SharedHost,
    lineage: Lineage,
) -> Result<bool, ProtocolError> {
    with_registry(host, |registry| registry.lineage_live(lineage))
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
    if let Some(refusal) = refused_opening(&url) {
        return Err(refused(refusal));
    }
    // A retried request reports the pane it opened.
    if let Some(owner) = with_registry(host, |registry| registry.browser_opened_by(operation))? {
        replayed_by(beside, &owner)?;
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
                // A worktree's old strip takes no new pane; its panes move to
                // the checkout's channel.
                let (view, index) = locate(&model, |pane| shows(pane, *session))
                    .filter(|(view, _)| !matches!(view.scope, Scope::Worktree { .. }))
                    .ok_or_else(|| {
                    refused(format!(
                        "{}, so a browser pane has nowhere to open beside it. Ask the person to open your session in a channel",
                        refusals::NO_SESSION_PANE
                    ))
                })?;
                let name = identity(host, *lineage, &view.panes[index])?;
                let owners = with_registry(host, |registry| registry.browser_owners())?;
                let last = after_lineage(view, index, *lineage, &owners);
                (view, last, (*lineage, name, BrowserControl::Agent))
            }
            Beside::Opener(opener) => {
                let found = with_registry(host, |registry| registry.browser_owner(*opener))?
                    .filter(|owner| owner.agent.control != BrowserControl::Ended);
                let Some(found) = found else {
                    return Err(refused(format!(
                        "Browser pane {opener} is no agent's, so its popup opens no pane"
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
            agent_title: None,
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
        edit_hook();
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
        // An edit already recorded under `operation` skips the guard, so
        // the pane it reports may be another session's.
        if let Ok((_, (Some(owner), _))) = &opened {
            replayed_by(beside, owner)?;
        }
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

/// Refuses a retried open's report of `owner` unless the session that sent
/// it opened that pane: another's operation describes nothing of its pane.
fn replayed_by(beside: Beside, owner: &Owner) -> Result<(), ProtocolError> {
    match beside {
        Beside::Session(lineage, _) if owner.agent.lineage != lineage => {
            Err(refused("That operation already opened another pane"))
        }
        _ => Ok(()),
    }
}

/// The index after which a new pane of `lineage` opens in `view`: past the
/// pane at `index` showing its session and the lineage's panes directly right
/// of it, so successive opens read left to right.
fn after_lineage(view: &View, index: usize, lineage: Lineage, owners: &[Owner]) -> usize {
    let ours = |pane: &Pane| {
        owners
            .iter()
            .any(|owner| owner.pane == pane.id && owner.agent.lineage == lineage)
    };
    index
        + view.panes[index + 1..]
            .iter()
            .take_while(|pane| ours(pane))
            .count()
}

/// What the pane's indicator calls the lineage: its agent's name, or the
/// title of the pane showing its session.
fn identity(host: &SharedHost, lineage: Lineage, session: &Pane) -> Result<String, ProtocolError> {
    let agent = with_execution(host, |registry| registry.lineage_agent(lineage))?;
    let shown = session.shown_title().trim();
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
            let owners = owners
                .into_iter()
                .filter(|owner| owner.agent.control != BrowserControl::Ended)
                .collect::<Vec<_>>();
            let mut lineages = owners
                .iter()
                .map(|owner| owner.agent.lineage)
                .collect::<Vec<_>>();
            lineages.sort_unstable_by_key(|lineage| lineage.0);
            lineages.dedup();
            let controlled = with_execution(host, |registry| {
                lineages
                    .into_iter()
                    .filter_map(|owner| {
                        terminals::controls_lineage(registry, lineage, owner)
                            .map(|controls| controls.then_some(owner))
                            .transpose()
                    })
                    .collect::<Result<Vec<_>, _>>()
            })?;
            owners
                .into_iter()
                .filter(|owner| controlled.contains(&owner.agent.lineage))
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
            return closed_before(host, origin, caller, browser);
        };
        let closer = if caller.is_some() {
            Closer::Agent
        } else {
            Closer::Person
        };
        let stranger = match caller {
            Some(lineage) => authorize(host, origin, lineage, &owner)?.then_some(lineage),
            None => None,
        };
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
        edit_hook();
        match edit_then_guarded(
            host,
            origin,
            edit,
            None,
            |_, db| Registry::guard_browser_close(db, &closing, closer),
            |_, _| Ok(()),
        ) {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
            }
            result => {
                result?;
                if let Some(lineage) = stranger {
                    terminals::attribute(lineage, "browser close", None);
                }
                return Ok(closing);
            }
        }
    }
}

/// A close of a pane that closed in the last few minutes, as a retry sends
/// it: the pane as `cagents browser close` closed it, to whoever could have
/// closed it. An agent is told plainly when the person closed it.
fn closed_before(
    host: &SharedHost,
    origin: ClientId,
    caller: Option<Lineage>,
    browser: BrowserId,
) -> Result<BrowserPane, ProtocolError> {
    let closed = with_registry(host, |registry| registry.browser_closed(browser))?;
    let Some(Closed {
        lineage: owner,
        closer,
        pane,
    }) = closed
    else {
        return Err(unknown(browser));
    };
    if let Some(lineage) = caller {
        if !with_execution(host, |registry| {
            terminals::controls_lineage(registry, lineage, owner)
        })? && !closes_any(host, origin)
        {
            return Err(unknown(browser));
        }
        if closer == Closer::Person {
            return Err(refused(format!(
                "{}{browser}; it is no longer open",
                refusals::CLOSED_BY_PERSON
            )));
        }
    }
    pane.ok_or_else(|| unknown(browser))
}

/// Validates that `origin`, acting for `lineage`, is authorized to close
/// `browser` right now, returning its current URL only when authorized (never
/// disclosing another session's or person's pane URL) so a sandboxed close
/// prompt only appears for panes the caller may close.
pub(in crate::host) fn preflight_agent_close(
    host: &SharedHost,
    origin: ClientId,
    lineage: Lineage,
    browser: BrowserId,
) -> Result<Option<String>, ProtocolError> {
    let Some(owner) = with_registry(host, |registry| registry.browser_owner(browser))? else {
        let pane = closed_before(host, origin, Some(lineage), browser)?;
        return Ok(Some(pane.url.as_str().to_owned()));
    };
    authorize(host, origin, lineage, &owner)?;
    let model = snapshot(host, None)?;
    let closing = describe(&model, &owner).ok_or_else(|| unknown(browser))?;
    Ok(Some(closing.url.as_str().to_owned()))
}

/// Refuses an agent's close of a pane it does not control now, unless its
/// approvals are Full: like the person, it may close any. Returns whether
/// that is why this one may be closed.
fn authorize(
    host: &SharedHost,
    origin: ClientId,
    lineage: Lineage,
    owner: &Owner,
) -> Result<bool, ProtocolError> {
    let browser = owner.agent.browser;
    let controls = with_execution(host, |registry| {
        terminals::controls_lineage(registry, lineage, owner.agent.lineage)
    })?;
    if controls && owner.agent.control == BrowserControl::Agent {
        return Ok(false);
    }
    if closes_any(host, origin) {
        return Ok(true);
    }
    if !controls {
        return Err(denied(format!(
            "Browser pane {browser} belongs to another session. An agent closes only the panes it, the terminals it started and the agents it started opened"
        )));
    }
    Err(denied(match owner.agent.control {
        BrowserControl::Ended => format!(
            "Browser pane {browser} is the person's now that the session that opened it closed"
        ),
        _ => format!(
            "The person took over browser pane {browser}; leave it to them until they return it"
        ),
    }))
}

/// Whether the agent connection `origin` may close any browser pane: only a
/// session on this computer with Full approvals, as they are now.
fn closes_any(host: &SharedHost, origin: ClientId) -> bool {
    terminals::reach(host, origin).is_ok_and(|reach| reach == terminals::Reach::Full)
}

/// Detaches the agents driving `browser` when dropped, so that no way out of
/// a take-over, a failure included, leaves one driving the page. Who controls
/// the pane is then read again, which returns it to them only if the record
/// still says it is theirs.
struct TakeOver<'a> {
    host: &'a SharedHost,
    browser: BrowserId,
}

impl Drop for TakeOver<'_> {
    fn drop(&mut self) {
        if let Some(bridge) = self.host.services().browser_cdp() {
            bridge.taken_over(self.browser);
            bridge.owners_changed();
        }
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
    let taking = if control == BrowserControl::Person {
        Some(TakeOver { host, browser })
    } else {
        None
    };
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
    // The agents are detached before anyone is told whose the page is, and
    // before any read that can fail.
    drop(taking);
    // Publishes the new control, also one an earlier request saved but
    // reported as failed.
    execution::announce(host, &registry);
    let model = snapshot(host, None)?;
    let mut after = before;
    after.agent.control = control;
    describe(&model, &after).ok_or_else(|| unknown(browser))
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

/// `owner`'s pane as `model` shows it, if it is still open. What a pane the
/// person has shows is left out: see [`BrowserPane::url`].
fn describe(model: &WorkspaceModel, owner: &Owner) -> Option<BrowserPane> {
    let (view, index) = locate(model, |pane| pane.id == owner.pane)?;
    let pane = &view.panes[index];
    let CardKind::Browser(session) = &pane.kind else {
        return None;
    };
    let agents = owner.agent.control == BrowserControl::Agent;
    Some(BrowserPane {
        pane: pane.id,
        browser: owner.agent.browser,
        scope: view.scope.clone(),
        url: if agents {
            session.current_url.clone()
        } else {
            BLANK_PAGE.parse().expect("the blank page is a URL")
        },
        title: if agents {
            pane.shown_title().to_owned()
        } else {
            String::new()
        },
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
        "{}{browser}: it closed, or no agent opened it. `cagents browser list` lists yours",
        refusals::UNKNOWN
    ))
}

fn refused(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

fn denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}
