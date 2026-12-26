//! Applies the person's choice about trusting projects to a chat's provider
//! process; see [`crate::project_trust`].
//!
//! A project the person turned off starts without what it brings, whoever
//! starts the chat and whatever the provider's own record says. cagents'
//! settings that can't be read may hold such a no, so they count as one for
//! every project, and the chat says that this is why. Any other project the
//! provider has an answer for is left to it, and one that can't be told
//! starts untrusted. A start fails over it in two cases only: the project is
//! off, and what it forbids was read but can't be handed over, or it is on in a
//! folder that is off, and that folder's MCP servers can't be left out.

use super::*;
use crate::{
    agent_execution::{Agent, Origin},
    chat::{
        Item,
        native_holder::ProjectLimits,
        protocol::{Adapter, ProcessSpec, SetupError, TransportSpec},
    },
    host::model::Registry,
    project_trust::{
        self, Asked, ClaudeOff, CodexFallback, CodexTrust, Decision, KeptLimits, Place,
    },
    settings::AppSettings,
    workspace_model::ModelProject,
};
use std::path::Path;

mod payer;

pub(in crate::host) use payer::settle as settle_payers;
pub(in crate::host) use project_trust::readable;

/// Muse's option to trust the folder it starts in.
const TRUST_WORKSPACE: &str = "--trust-workspace";

/// Trusts the project of the chat `session` for the process `spec` starts, or
/// not, and keeps it on its account. Returns the rows that say what stays off,
/// couldn't be read or isn't used. An error is for the person, whose message
/// the refused start leaves unsent.
pub(super) fn apply(
    host: &SharedHost,
    session: &Session,
    managed: bool,
    spec: &mut ProcessSpec,
    adapter: &mut dyn Adapter,
) -> Result<Vec<Item>, String> {
    let off = apply_with(host, session, managed, own_settings, spec, adapter)?;
    // Unit tests share one installation, whose answers aren't theirs.
    let paid = if cfg!(test) {
        None
    } else {
        let store = project_trust::payer::Store::installation();
        payer::apply(session, store.as_ref(), spec)
    };
    Ok(off.into_iter().chain(paid).collect())
}

/// cagents' own settings, `None` where they can't be read.
fn own_settings() -> Option<AppSettings> {
    crate::instance::settings_path().and_then(|path| readable(crate::settings::read_file(&path)))
}

/// `mode`, which the conversation of `session` had in an earlier process, or
/// as much of it as its project leaves a chat where that is off. The provider
/// reported the mode, so the project itself can have set it while it was on.
/// `launch` starts the next process, and a mode somebody asked for with it
/// stands, as does one somebody picked for the conversation. The caller holds
/// neither the registry nor the host.
pub(in crate::host) fn mode_within_limits(
    host: &SharedHost,
    session: &Session,
    launch: &chat::Launch,
    mode: String,
) -> String {
    mode_within(host, session, launch, own_settings().as_ref(), mode)
}

fn mode_within(
    host: &SharedHost,
    session: &Session,
    launch: &chat::Launch,
    settings: Option<&AppSettings>,
    mode: String,
) -> String {
    if !matches!(launch.provider, Provider::Claude | Provider::Codex) {
        return mode;
    }
    if super::super::agent_execution::continuation::is_picked(host, session, &mode) {
        return mode;
    }
    let mut spec = ProcessSpec::from(&launch.recipe);
    let Some((place, asked)) = off_now(host, session, &spec, settings) else {
        return mode;
    };
    let unread = settings.is_none();
    match launch.provider {
        Provider::Claude => {
            let named = names(&spec.arguments, &CLAUDE_MODES);
            match claude_off(launch, &place, asked, unread, &mut spec.arguments) {
                Ok(off) => off.mode_within(named, mode),
                Err(_) => mode,
            }
        }
        Provider::Codex => {
            let (trust, _) =
                project_trust::start_codex_off(&launch.recipe, &place, asked, unread, None);
            chat::protocol::codex::mode_within(&trust, mode)
        }
        _ => mode,
    }
}

/// What holds the Codex conversation of `session` as this daemon takes it up
/// from its server: what its project left it when that started, by `limits`, and
/// the mode somebody picked for it since. The project's files say nothing here,
/// as an agent can have changed them, unless what started the server kept no
/// record. Then `registered` tells whether the project is off now. The caller
/// holds neither the registry nor the host.
pub(super) fn taken_up(
    host: &SharedHost,
    session: &Session,
    limits: &ProjectLimits,
    registered: impl FnOnce() -> Result<Registered, SetupError>,
) -> Result<Option<CodexTrust>, SetupError> {
    taken_up_with(host, session, limits, own_settings, registered)
}

fn taken_up_with(
    host: &SharedHost,
    session: &Session,
    limits: &ProjectLimits,
    settings: impl FnOnce() -> Option<AppSettings>,
    registered: impl FnOnce() -> Result<Registered, SetupError>,
) -> Result<Option<CodexTrust>, SetupError> {
    let now;
    let limits = match limits {
        ProjectLimits::Nothing => return Ok(None),
        ProjectLimits::Kept(limits) => limits.as_ref(),
        ProjectLimits::Unrecorded => {
            let recipe = &session.launch.recipe;
            let (projects, asked) = registered()?;
            let settings = settings();
            let spec = ProcessSpec::from(recipe);
            let Some(place) = place_off(&spec, projects.as_deref(), settings.as_ref()) else {
                return Ok(None);
            };
            let unread = settings.is_none();
            let (trust, _) = project_trust::start_codex_off(recipe, &place, asked, unread, None);
            now = KeptLimits::of(&trust);
            &now
        }
    };
    let chats = host.services().unfinished();
    let picked = chats.and_then(|chats| chats.picked_mode(session));
    Ok(Some(limits.restored(picked.as_deref())))
}

/// The person's projects, `None` where they can't be read, and which modes a
/// chat's launch names because somebody asked for them.
type Registered = (Option<Vec<ModelProject>>, Asked);

/// What `registry` has of that for the chat of `session`.
pub(super) fn registered(registry: &Registry, session: &Session) -> Registered {
    let asked = asked(registry, &agent_of(registry, session), false);
    (registry.projects().ok(), asked)
}

/// Where a process of `spec` started now for `session` works if its project is
/// off, and which modes its launch names because somebody asked for them.
fn off_now(
    host: &SharedHost,
    session: &Session,
    spec: &ProcessSpec,
    settings: Option<&AppSettings>,
) -> Option<(Place, Asked)> {
    let (projects, asked) = match super::super::agent_execution::registry(host) {
        Ok(registry) => {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registered(&registry, session)
        }
        // A daemon that keeps no projects has none to speak of.
        Err(_) => (Some(Vec::new()), Asked::Both),
    };
    Some((place_off(spec, projects.as_deref(), settings)?, asked))
}

/// Where a process of `spec` works if its project is off. `projects` are the
/// person's, `None` where they can't be read.
fn place_off(
    spec: &ProcessSpec,
    projects: Option<&[ModelProject]>,
    settings: Option<&AppSettings>,
) -> Option<Place> {
    let home = spec.environment.get("HOME").map(Path::new);
    let listed = with_answered(projects, settings);
    let unread = projects.is_none();
    off_place(&spec.working_directory, &listed, home, settings, unread)
}

/// What the chat of `session` would say it leaves out if it was started now, if
/// its project is off: nothing where it has nothing to say. The caller doesn't
/// hold the registry.
pub(in crate::host) fn off_notice(host: &SharedHost, session: &Session) -> Option<String> {
    off_notice_with(host, session, own_settings().as_ref())
}

fn off_notice_with(
    host: &SharedHost,
    session: &Session,
    settings: Option<&AppSettings>,
) -> Option<String> {
    let launch = &session.launch;
    let mut spec = ProcessSpec::from(&launch.recipe);
    let (place, asked) = off_now(host, session, &spec, settings)?;
    let unread = settings.is_none();
    let notice = match launch.provider {
        // One that can't start says why to the person only.
        Provider::Claude => claude_off(launch, &place, asked, unread, &mut spec.arguments)
            .ok()
            .and_then(|off| off.notice),
        Provider::Codex => {
            let chats = host.services().unfinished();
            let picked = chats.and_then(|chats| chats.picked_mode(session));
            let picked = picked.as_deref();
            Some(project_trust::start_codex_off(&launch.recipe, &place, asked, unread, picked).1)
        }
        provider => project_trust::start_off(provider, &launch.recipe, &place, unread),
    };
    Some(match notice.map(|notice| notice.content) {
        Some(chat::ItemContent::Delivery { body, .. }) => body,
        _ => String::new(),
    })
}

/// The agent whose chat `session` is.
fn agent_of(registry: &Registry, session: &Session) -> Result<Option<Agent>, String> {
    // A closed agent's session may still be open in another agent's.
    let agent = registry.agent_of_session(session.id)?;
    match &session.launch.session_id {
        Some(conversation) if agent.as_ref().is_none_or(|agent| agent.closed) => {
            Ok(registry.open_agent_started_with(conversation)?.or(agent))
        }
        _ => Ok(agent),
    }
}

/// Which modes the launch of `agent`'s chat names because somebody asked for
/// them. The person's own chats, and their automations, are taken to name no
/// others, though a saved command that an agent proposed names that agent's:
/// the person ran it as it is. One that can't be told isn't taken for asked.
fn asked(registry: &Registry, agent: &Result<Option<Agent>, String>, managed: bool) -> Asked {
    match agent {
        Ok(Some(agent)) if matches!(agent.origin, Origin::Child { .. }) => registry
            .agent_asked_mode(agent.id)
            .map_or(Asked::Neither, |mode| Asked::with(mode.as_deref())),
        Ok(Some(_)) => Asked::Both,
        // An execution always has an agent.
        Ok(None) if !managed => Asked::Both,
        Ok(None) | Err(_) => Asked::Neither,
    }
}

/// The projects in `registered` and the folders the person answered no for in
/// `settings`: an answer outlasts the project it was given for.
fn with_answered(
    registered: Option<&[ModelProject]>,
    settings: Option<&AppSettings>,
) -> Vec<ModelProject> {
    let answered = settings.into_iter().flat_map(project_trust::turned_off);
    let registered = registered.into_iter().flatten().cloned();
    registered.chain(answered).collect()
}

/// Where a chat in `directory` works if its project is off. `unread` says that
/// the person's projects can't be read, so that any folder may be one.
fn off_place(
    directory: &Path,
    projects: &[ModelProject],
    home: Option<&Path>,
    settings: Option<&AppSettings>,
    unread: bool,
) -> Option<Place> {
    let off = Place::off(directory, projects, home, settings);
    if off.is_none() && settings.is_none() && unread {
        return Place::alone(directory, home);
    }
    off
}

fn apply_with(
    host: &SharedHost,
    session: &Session,
    managed: bool,
    settings: impl FnOnce() -> Option<AppSettings>,
    spec: &mut ProcessSpec,
    adapter: &mut dyn Adapter,
) -> Result<Option<Item>, String> {
    // A transcript starts nothing.
    if matches!(spec.transport, TransportSpec::History) {
        return Ok(None);
    }
    let launch = &session.launch;
    let provider = launch.provider;
    let read = || {
        let registry = super::super::agent_execution::registry(host).map_err(|e| e.to_string())?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = agent_of(&registry, session);
        let asked = asked(&registry, &agent, managed);
        let projects = registry.projects().map_err(|e| e.to_string())?;
        Ok::<_, String>((projects, agent, asked))
    };
    let registered = read();
    let settings = settings();
    // A daemon that keeps no projects has none to speak of.
    let kept = registered.is_ok() || super::super::agent_execution::registry(host).is_ok();
    let home = spec.environment.get("HOME").map(Path::new);
    let listed = registered.as_ref().ok().map(|(projects, ..)| &projects[..]);
    let projects = with_answered(listed, settings.as_ref());
    let unread = kept && registered.is_err();
    let directory = &spec.working_directory;
    let off = off_place(directory, &projects, home, settings.as_ref(), unread);
    if let Some(place) = &off {
        let unknown = if unread { Asked::Neither } else { Asked::Both };
        let asked = registered.as_ref().map_or(unknown, |(.., asked)| *asked);
        let chats = host.services().unfinished();
        let picked = chats.and_then(|chats| chats.picked_mode(session));
        let unread = settings.is_none();
        return turn_off(launch, place, asked, unread, picked, spec, adapter);
    }
    let place = Place::of(&spec.working_directory, &projects, home);
    // A server this chat doesn't start is as it is.
    if matches!(spec.transport, TransportSpec::UnixWebSocket { .. }) {
        return Ok(None);
    }
    let agent = match registered {
        Ok((_, agent, _)) => agent,
        Err(error) => {
            tracing::warn!(%error, "Cannot read projects to trust one");
            spec.arguments
                .retain(|argument| argument != TRUST_WORKSPACE);
            // Left unsaid, Codex could record the folder as trusted.
            if provider == Provider::Codex
                && let Some(untrusted) =
                    project_trust::codex_undecided(&launch.recipe, &spec.working_directory)
            {
                adapter.trust_project(untrusted);
            }
            if provider == Provider::Codex {
                let place = Place::alone(&spec.working_directory, None);
                keep_asking(&launch.recipe, place.as_ref(), false, spec, adapter);
            }
            let holds_back = matches!(
                provider,
                Provider::Claude | Provider::Codex | Provider::Muse
            );
            return Ok((kept && holds_back).then(project_trust::projects_unread));
        }
    };
    let (Some(place), Some(settings)) = (place, settings) else {
        // The person may have trusted it in Codex all the same.
        if provider == Provider::Codex {
            let place = Place::alone(&spec.working_directory, None);
            keep_asking(&launch.recipe, place.as_ref(), false, spec, adapter);
        }
        return Ok(None);
    };
    let place = place.with_off_around(&settings);
    if !place.is_off_around() {
        adapter.project_is_on();
    }
    if provider == Provider::Claude {
        project_trust::without_servers_around(&mut spec.arguments, &launch.recipe, &place)?;
    }
    // A launch recorded in a terminal may carry the trust it had then.
    if provider == Provider::Muse {
        spec.arguments
            .retain(|argument| argument != TRUST_WORKSPACE);
    }
    let decision = project_trust::decide(provider, &launch.recipe, &place, &settings);
    // A chat's trust follows whose it is now, and the project and settings as
    // they are now, never how its conversation began. An agent that has to ask
    // may write the rules a project brings, so handing them to an agent it
    // starts would let that one do what it can't. While an agent another agent
    // started is open, that agent can start, prompt and resume it, so its chat
    // goes without trust, whoever asks for this start: the person's request
    // and the agent's look the same here. Once it is closed only the person
    // can reopen the conversation, and it is theirs like any other, whether it
    // was a chat or in a terminal.
    let agent_unread = agent.is_err();
    let started_by_agent = match agent {
        Ok(Some(agent)) => {
            (managed || !agent.closed) && matches!(agent.origin, Origin::Child { .. })
        }
        // An execution always has an agent.
        Ok(None) => managed,
        Err(_) => true,
    };
    // Codex refuses to start in a project it trusts whose configuration it
    // can't read. Nobody asked for that trust, so the chat starts without it.
    let unreadable = (provider == Provider::Codex && decision == Decision::Trust)
        .then(|| project_trust::codex_unreadable(&place))
        .flatten();
    match &decision {
        Decision::ProvidersOwn | Decision::RecordUnread(_) => {
            if provider == Provider::Codex {
                if let Some(untrusted) = project_trust::codex_unanswered(&launch.recipe, &place) {
                    adapter.trust_project(untrusted);
                }
                keep_asking(&launch.recipe, Some(&place), false, spec, adapter);
                adapter.fall_back_without_project(CodexFallback::new(&launch.recipe, &place));
            }
            let Decision::RecordUnread(record) = &decision else {
                return Ok(None);
            };
            return Ok(project_trust::brings(provider, &launch.recipe, &place)
                .record_unread(provider, record));
        }
        Decision::Trust if !started_by_agent && unreadable.is_none() => {
            match provider {
                Provider::Claude => {
                    project_trust::trust_claude(&mut spec.arguments, &launch.recipe, &place);
                }
                Provider::Muse => spec.arguments.push(TRUST_WORKSPACE.into()),
                _ => {
                    let trust = project_trust::codex_trust(&launch.recipe, &place, true);
                    tell_codex(trust, &place, spec, adapter);
                    keep_asking(&launch.recipe, Some(&place), true, spec, adapter);
                    adapter.fall_back_without_project(CodexFallback::new(&launch.recipe, &place));
                }
            }
            return Ok(project_trust::brings(provider, &launch.recipe, &place).trusted_unread());
        }
        // One that is off has started above.
        Decision::Trust | Decision::Refuse | Decision::Ask => {}
    }
    let mut left = None;
    if provider == Provider::Codex {
        let trust = project_trust::codex_trust(&launch.recipe, &place, false);
        left = trust.left();
        tell_codex(trust, &place, spec, adapter);
        keep_asking(&launch.recipe, None, false, spec, adapter);
    }
    let off = project_trust::brings(provider, &launch.recipe, &place);
    if off.is_nothing() {
        return Ok(None);
    }
    let remedy = if agent_unread {
        "cagents couldn’t read whether an agent started this chat, so it doesn’t trust the project for it.".into()
    } else if started_by_agent {
        format!(
            "An agent started this chat, which doesn’t trust the project for it. To have these in such chats, trust the project in {} itself.",
            provider.label()
        )
    } else if let Some(path) = &unreadable {
        format!(
            "Codex can’t read {}. Once it is corrected, a new chat has them.",
            project_trust::shown(path)
        )
    } else if !place.confirmed() {
        format!(
            "cagents can’t confirm which project {} belongs to, so it isn’t trusted by itself. To have what it brings, trust the folder in {} itself.",
            project_trust::shown(place.checkout()),
            provider.label()
        )
    } else {
        // The chat may be read on another computer, whose Settings are others.
        let computer = crate::mobile::host_name()
            .map(|name| format!(" on {name}"))
            .unwrap_or_default();
        format!(
            "You can trust the project in Settings{computer}, under Projects. A new chat then has them."
        )
    };
    let still_runs = (decision == Decision::Ask)
        .then(|| project_trust::still_runs(provider, &launch.recipe))
        .flatten();
    let remedy = left
        .into_iter()
        .chain(still_runs)
        .chain([remedy])
        .collect::<Vec<_>>();
    Ok(Some(off.left_out(&remedy.join(" "))))
}

/// Settles a Codex chat's trust in `place`. Codex reads the servers of a folder
/// for the whole process too, so that is told where one around it is off.
fn tell_codex(
    trust: project_trust::CodexTrust,
    place: &Place,
    spec: &mut ProcessSpec,
    adapter: &mut dyn Adapter,
) {
    if place.is_off_around() {
        spec.arguments.splice(0..0, trust.options());
    }
    adapter.trust_project(trust);
}

/// Has a Codex chat ask before most commands where its configuration says so in
/// a way that Codex refuses; see [`project_trust::codex_always_asks`].
fn keep_asking(
    recipe: &crate::model::LaunchRecipe,
    place: Option<&Place>,
    trusted_here: bool,
    spec: &mut ProcessSpec,
    adapter: &mut dyn Adapter,
) {
    if project_trust::codex_always_asks(recipe, place, trusted_here) {
        let options = project_trust::CODEX_ALWAYS_ASKS.map(str::to_owned);
        spec.arguments.splice(0..0, options);
        adapter.always_ask();
    }
}

/// Starts the chat of `launch` without what `place`, a project that is off,
/// brings. `asked` says which modes it names because somebody asked for them,
/// `settings_unread` that the project is off because cagents' settings couldn't
/// be read, and `picked` which mode the conversation has because somebody picked
/// it.
fn turn_off(
    launch: &chat::Launch,
    place: &Place,
    asked: Asked,
    settings_unread: bool,
    picked: Option<String>,
    spec: &mut ProcessSpec,
    adapter: &mut dyn Adapter,
) -> Result<Option<Item>, String> {
    if matches!(spec.transport, TransportSpec::UnixWebSocket { .. }) {
        return Ok(Some(project_trust::joined_server(settings_unread)));
    }
    match launch.provider {
        Provider::Claude => {
            let arguments = &mut spec.arguments;
            let off = claude_off(launch, place, asked, settings_unread, arguments)?;
            adapter.restrict(&off.limits);
            Ok(off.notice)
        }
        Provider::Codex => {
            let (trust, notice) = project_trust::start_codex_off(
                &launch.recipe,
                place,
                asked,
                settings_unread,
                picked.as_deref(),
            );
            // Codex reads the project's servers for the whole process too.
            spec.arguments.splice(0..0, trust.options());
            adapter.trust_project(trust);
            keep_asking(&launch.recipe, None, false, spec, adapter);
            Ok(Some(notice))
        }
        provider => {
            // A launch recorded in a terminal may carry the trust it had.
            if provider == Provider::Muse {
                spec.arguments
                    .retain(|argument| argument != TRUST_WORKSPACE);
            }
            Ok(project_trust::start_off(
                provider,
                &launch.recipe,
                place,
                settings_unread,
            ))
        }
    }
}

/// Claude Code's options that name a permission mode.
const CLAUDE_MODES: [&str; 2] = ["--permission-mode", "--dangerously-skip-permissions"];

fn names(arguments: &[String], options: &[&str]) -> bool {
    arguments
        .iter()
        .filter_map(|argument| argument.split('=').next())
        .any(|name| options.contains(&name))
}

/// Whether `arguments` name settings of their own for Claude Code, or leave some
/// out. Those can say otherwise than the person's.
pub(in crate::host) fn names_settings(arguments: &[String]) -> bool {
    names(arguments, &["--settings", "--setting-sources"])
}

/// Starts the Claude Code chat of `launch`, with `arguments`, without what
/// `place` brings. `asked` says whether somebody asked for a mode they name.
fn claude_off(
    launch: &chat::Launch,
    place: &Place,
    asked: Asked,
    settings_unread: bool,
    arguments: &mut Vec<String>,
) -> Result<ClaudeOff, String> {
    let own_mode = chat::claude_own_default_mode(&launch.recipe);
    let named = names(arguments, &CLAUDE_MODES);
    let chosen =
        named && asked != Asked::Neither || chat::claude_environment_names_mode(&launch.recipe);
    let unasked = (!chosen).then(|| own_mode.as_deref().unwrap_or("default"));
    // One the launch names stands, and so does what its settings leave to
    // Claude Code.
    let leaves_mode = named || names_settings(arguments);
    project_trust::start_claude_off(
        arguments,
        &launch.recipe,
        place,
        own_mode.as_deref().filter(|_| !leaves_mode),
        unasked,
        settings_unread,
    )
}

#[cfg(test)]
mod tests;
