//! Keeps a Claude chat on the account it was given where its project's
//! settings would have it pay with something else; see
//! [`crate::project_trust::payer`].

use super::*;
use crate::{
    account::{probe::shell_key, shell_route},
    model::LaunchRecipe,
    project_trust::payer::{self, Found, Store},
    workspace_model::primary_checkout,
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::Duration,
};

/// Has the process that `spec` starts for `session` go without what its
/// project would pay with, where its account needs nothing for that. Returns
/// the row about it. A project that is off has none of its settings read by
/// Claude Code, so there is nothing to leave out.
pub(super) fn apply(
    session: &Session,
    store: Option<&Store>,
    spec: &mut ProcessSpec,
) -> Option<Item> {
    if session.launch.provider != Provider::Claude
        || !matches!(spec.transport, TransportSpec::JsonLines)
    {
        return None;
    }
    // What the account goes without counts for nothing here either.
    spec.withhold_environment();
    let recipe = LaunchRecipe {
        program: spec.program.clone(),
        arguments: spec.arguments.clone(),
        working_directory: spec.working_directory.clone(),
        environment: spec.environment.clone(),
        unset_environment: spec.unset_environment.clone(),
    };
    let agreed = store.map(Store::load).unwrap_or_default();
    if !shell_key::has_own(&|name| recipe.environment.get(name).cloned()) {
        return None;
    }
    payer::start(&mut spec.arguments, &recipe, &agreed, || {
        // An account that was added goes without anything of the shell's.
        if shell_route::is_added(&recipe.unset_environment) {
            Default::default()
        } else {
            crate::model::agent_recovery::fresh_native_environment(Provider::Claude, false)
        }
    })
}

/// How long the settings of one project are read for. A disk that is gone may
/// never answer.
const LOOK: Duration = Duration::from_secs(10);
/// After how many folders that didn't answer the rest are left for later.
const MOST_LATE: usize = 4;

/// Keeps what projects are paying with as cagents starts, before the person
/// can add another, whose settings they are asked about.
pub(in crate::host) fn settle(host: &SharedHost) {
    if let Some(store) = Store::installation().filter(|_| !cfg!(test)) {
        let environment =
            crate::model::agent_recovery::fresh_native_environment(Provider::Claude, false);
        if let Err(error) = settle_in(host, &store, own_settings(), environment) {
            tracing::warn!(%error, "what projects already paid with can’t be kept");
        }
    }
}

/// No record is kept of each chat the person had, so every project they ever
/// added counts as one that Claude chats ran in.
pub(super) fn settle_in(
    host: &SharedHost,
    store: &Store,
    settings: Option<AppSettings>,
    environment: BTreeMap<String, String>,
) -> std::io::Result<()> {
    store.settle(|unread| {
        let (directories, registered) = {
            let registry = super::super::super::agent_execution::registry(host)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (registry.claude_directories()?, registry.projects()?)
        };
        let folders = unread.unwrap_or_else(|| {
            let checkouts = directories
                .iter()
                .map(|directory| primary_checkout(directory));
            checkouts.map(Path::to_owned).collect()
        });
        let projects = with_answered(Some(&registered), settings.as_ref());
        let known = Arc::new((projects, settings, environment));
        let mut late = 0;
        let looked = folders.into_iter().map(|folder| {
            let (tell, told) = mpsc::channel();
            let (known, directory) = (Arc::clone(&known), folder.clone());
            let looking = late < MOST_LATE
                && std::thread::Builder::new()
                    .name("cagents-project-payer".into())
                    .spawn(move || tell.send(look(directory, &known)))
                    .is_ok();
            let found = looking.then(|| told.recv_timeout(LOOK));
            late += usize::from(matches!(found, Some(Err(_))));
            (folder, found.and_then(Result::ok).flatten())
        });
        Ok(looked.collect())
    })
}

/// What the project in `directory` brings to pay with. One that is off brings
/// nothing, nor does a worktree deleted from within a project that is there.
/// `None` where that can't be read.
pub(super) fn look(
    directory: PathBuf,
    (projects, settings, environment): &(
        Vec<ModelProject>,
        Option<AppSettings>,
        BTreeMap<String, String>,
    ),
) -> Option<Vec<Found>> {
    let home = environment.get("HOME").map(Path::new);
    if off_place(&directory, projects, home, settings.as_ref(), false).is_some() {
        return Some(Vec::new());
    }
    let deleted = |project: &ModelProject| {
        let checkout = primary_checkout(&project.repository);
        directory.starts_with(checkout) && checkout.is_dir()
    };
    if matches!(directory.try_exists(), Ok(false)) && projects.iter().any(deleted) {
        return Some(Vec::new());
    }
    Found::in_use(&LaunchRecipe {
        program: String::new(),
        arguments: Vec::new(),
        working_directory: directory,
        environment: environment.clone(),
        unset_environment: Default::default(),
    })
}
