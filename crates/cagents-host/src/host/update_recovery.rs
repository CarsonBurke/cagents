//! Recover this update's acknowledged preparation without starting providers.
use super::{
    HostError, agent_execution, chat, model,
    state::{self, SharedHost},
    steps,
};
use crate::instance::state_claim::{BootComputer, StateClaim};
use crate::upgrade::{
    handoff::{Carried, EndedByReboot, Phase, Store},
    recovery::{self, verified::ready},
};
use std::collections::BTreeSet;

/// Starts as after any other reboot when one interrupted an update: panes and
/// agents recover from their saved records, and the settings decide what
/// resumes by itself. [`super::save_abandoned_identities`] then saves what only
/// the checkpoint recorded. Returns whether there was such a checkpoint. A
/// failure to set it aside is an error, as going on would lose that record.
///
/// Only `claim` can show that the boot was this computer's. One that another
/// computer ran refuses this start, as that computer's update may be at work.
/// Where nothing recorded the computer, as with every claim of version 0.2.19,
/// restore decides from the checkpoint alone. It isn't asked where the reboot
/// left its replay no way to succeed: it would restart conversations before it
/// found out, and again at every later start.
pub(super) fn set_aside_ended_by_reboot(
    host: &SharedHost,
    claim: Option<&StateClaim>,
) -> Result<bool, HostError> {
    let daemon = crate::process::current_executable()?;
    set_aside_ended_by_reboot_with(host, claim, &daemon)
}

fn set_aside_ended_by_reboot_with(
    host: &SharedHost,
    claim: Option<&StateClaim>,
    daemon: &std::path::Path,
) -> Result<bool, HostError> {
    let failed = |error: String| HostError::Io(std::io::Error::other(error));
    let Some(store) = Store::existing().map_err(failed)? else {
        return Ok(false);
    };
    let boot = host.proof().boot_id.clone();
    let ran_on =
        |boot: &_| claim.map_or(BootComputer::Unknown, |claim| claim.computer_of_boot(boot));
    // An error is no proof that the update finished.
    let settled = || {
        matches!(
            recovery::classify_retained_prepared(&store.path, daemon),
            Ok(Some(_))
        )
    };
    let ended = store.archive_ended_by_reboot(&boot, ran_on, settled).map_err(|error| {
        failed(format!("This computer restarted during an update, and its checkpoint could not be set aside: {error}"))
    })?;
    let (source, archive) = match ended {
        EndedByReboot::No => return Ok(false),
        EndedByReboot::LeftForRestore => {
            // Restore refuses one it can't read.
            let lost = store.load().ok().flatten().is_some_and(|checkpoint| {
                checkpoint.phase == Phase::Ready && state::loses_carried_terminal(&checkpoint)
            });
            return if lost {
                Err(HostError::UpdateFromAnotherBoot)
            } else {
                Ok(false)
            };
        }
        EndedByReboot::AnotherComputers => return Err(HostError::UpdateFromAnotherBoot),
        EndedByReboot::Finished { archive } => {
            tracing::info!(archive = %archive.display(),
                "set aside the checkpoint of an update that finished before this computer restarted");
            return Ok(false);
        }
        EndedByReboot::SetAside { source, archive } => (source, archive),
    };
    tracing::warn!(archive = %archive.display(),
        "this computer restarted during an update; its checkpoint was set aside and nothing was replayed");
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .update_ended_by_reboot = Some(source);
    Ok(true)
}

/// A settled outcome says only that this exact Prepared checkpoint has already
/// been handled. It supplies no launch recipes or renewed execution authority.
pub(super) fn restore_settled(host: &SharedHost) -> Result<bool, String> {
    let store = Store::discover()?;
    let daemon = crate::process::current_executable().map_err(|error| error.to_string())?;
    restore_settled_from(host, &store.path, &daemon)
}

pub(super) fn restore_settled_from(
    host: &SharedHost,
    checkpoint: &std::path::Path,
    daemon: &std::path::Path,
) -> Result<bool, String> {
    let Some(settled) = recovery::classify_retained_prepared(checkpoint, daemon)? else {
        return Ok(false);
    };
    tracing::info!(checkpoint = %checkpoint.display(),
        "settled update checkpoint identified; adopting current holders and retaining paused history");
    restore_recovered(host, checkpoint, daemon, settled)
}

/// Ordinary startup restores only current, authenticated holders and the
/// current Ready checkpoint. Archived update evidence cannot recreate panes.
pub(super) fn restore_ordinary(host: &SharedHost) -> Result<(), String> {
    restore_ordinary_with(
        host,
        std::path::Path::new("/proc"),
        Admission::Ordinary {
            observed_digest: None,
        },
    )
    .map(|_| ())
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn restore_ordinary_with_process_fixture(
    host: &SharedHost,
    processes: &std::path::Path,
) -> Result<(), String> {
    restore_ordinary_with(
        host,
        processes,
        Admission::Ordinary {
            observed_digest: None,
        },
    )
    .map(|_| ())
}

#[cfg(target_os = "macos")]
pub(super) struct ParkedInstalledReady {
    pub(super) restored: state::RestoredUpgrade,
    pub(super) capture: ready::ReadyCapture,
    pub(super) checkpoint: crate::upgrade::handoff::Checkpoint,
}

#[cfg(target_os = "macos")]
pub(super) fn park_installed_ready(
    host: &SharedHost,
    admission: &recovery::ReadyAdmission,
) -> Result<Option<ParkedInstalledReady>, String> {
    if !admission.has_carried_work() || !admission.can_park_checkpoint()? {
        return Ok(None);
    }
    park_carried_ready(host, admission.checkpoint_digest())
}

#[cfg(target_os = "macos")]
pub(super) fn park_carried_ready(
    host: &SharedHost,
    digest: &str,
) -> Result<Option<ParkedInstalledReady>, String> {
    let Some(ready::ObservedCarriedReady {
        capture,
        store,
        checkpoint,
    }) = ready::observe_carried(digest)?
    else {
        return Ok(None);
    };
    Ok(
        state::stage_installed_carried_terminals(host, store, &checkpoint)?.map(|restored| {
            ParkedInstalledReady {
                restored,
                capture,
                checkpoint,
            }
        }),
    )
}

#[cfg(target_os = "macos")]
pub(super) fn restore_installed_ready(
    host: &SharedHost,
    admission: &recovery::ReadyAdmission,
) -> Result<state::RestoredUpgrade, String> {
    restore_ordinary_with(
        host,
        std::path::Path::new("/proc"),
        Admission::InstalledReady(admission.checkpoint_digest()),
    )
}

#[cfg(target_os = "macos")]
pub(super) fn finish_parked_ready(
    host: &SharedHost,
    capture: ready::ReadyCapture,
    checkpoint: &crate::upgrade::handoff::Checkpoint,
) -> Result<(), String> {
    state::finish_installed_carried_terminals(host)?;
    for chat in &checkpoint.chats {
        super::chat::restore_ready_checkpoint(host, &chat.source, checkpoint)?;
    }
    let recovered = {
        let state = host.lock().unwrap_or_else(|error| error.into_inner());
        checkpoint
            .chats
            .iter()
            .map(|chat| {
                let record = state
                    .chats
                    .get(&chat.source.id)
                    .ok_or_else(|| format!("Retained chat {} did not reopen", chat.source.id))?;
                let mut replacement = record.session();
                replacement.launch.session_id = record.handle().session_id();
                replacement.native_continuity = record.handle().native_continuity();
                Ok(crate::upgrade::handoff::RecoveredChat {
                    evidence: chat.clone(),
                    replacement,
                    aliases: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    if !recovered.is_empty() {
        let store = Store::discover()?;
        let reattached = recovered
            .iter()
            .map(|chat| chat.evidence.source.id)
            .collect::<Vec<_>>();
        store.record_recovered(&recovered)?;
        store.record_unattached(&[], &reattached)?;
    }
    chat::retained_actor::reconcile_previous_boot_history(host)?;
    publish_ready_effects(host, Some(capture))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn restore_observed_adoption(host: &SharedHost, digest: &str) -> Result<(), String> {
    restore_ordinary_with(
        host,
        std::path::Path::new("/proc"),
        Admission::Ordinary {
            observed_digest: Some(digest),
        },
    )
    .map(|_| ())
}

enum Admission<'a> {
    Ordinary {
        observed_digest: Option<&'a str>,
    },
    #[cfg(target_os = "macos")]
    InstalledReady(&'a str),
}

fn restore_ordinary_with(
    host: &SharedHost,
    processes: &std::path::Path,
    admission: Admission<'_>,
) -> Result<state::RestoredUpgrade, String> {
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: previous boot history", None);
    chat::retained_actor::reconcile_previous_boot_history(host)?;
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: capture Ready", None);
    steps::done("earlier boots");
    let ready_capture = ready::capture()?;
    let captured_digest = ready_capture
        .as_ref()
        .map(ready::ReadyCapture::checkpoint_digest);
    let observed_digest = match admission {
        Admission::Ordinary { observed_digest } => observed_digest.or(captured_digest),
        #[cfg(target_os = "macos")]
        Admission::InstalledReady(expected) => {
            if captured_digest != Some(expected) {
                return Err("Installed startup lost its acknowledged Ready capture".into());
            }
            captured_digest
        }
    };
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: restore upgrade checkpoint", None);
    let mut restored = state::restore_upgrade_with_digest(host, processes, observed_digest)?;
    #[cfg(target_os = "macos")]
    if matches!(admission, Admission::InstalledReady(_)) && !restored.claimed_checkpoint() {
        return Err("The installed successor stopped before claiming its Ready checkpoint".into());
    }
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: restore terminal holders", None);
    steps::done("checkpoint");
    state::restore_orphaned_holders(host)?;
    if let Some(detail) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .startup_recovery()
    {
        return Err(detail.to_owned());
    }
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: restore native holders", None);
    steps::done("terminals");
    chat::restore_orphaned_native(host, &restored.unattached)?;
    if let Some(detail) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .startup_recovery()
    {
        return Err(detail.to_owned());
    }
    steps::done("chats");
    // What it didn't reach is no session that ended, so nothing may be made of
    // its absence.
    let complete = !host.lifecycle().taking_up().is_interrupted();
    if complete {
        publish_ready_effects(host, ready_capture)?;
    }
    if matches!(admission, Admission::Ordinary { .. }) {
        restored.finish(host)?;
    }
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: optional archived proof", None);
    if complete {
        publish_archived_proof(host);
    }
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: complete", None);
    steps::done("runs");
    Ok(restored)
}

fn publish_ready_effects(
    host: &SharedHost,
    ready_capture: Option<ready::ReadyCapture>,
) -> Result<(), String> {
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: reconcile retired actors", None);
    chat::retained_actor::reconcile_retired_actors(host)?;
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: reconcile startup losses", None);
    chat::retained_actor::reconcile_startup_losses(host)?;
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: restore current presentations", None);
    model::floor::restore_presentations(None)?;
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: reconcile retained runs", None);
    let retained_runs = chat::retained_actor::retained_runs(host);
    settle_agents(host, &retained_runs)?;
    let (proof, terminals, chats) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let chats = state
            .chats
            .values()
            .map(|record| {
                let mut session = record.session();
                session.launch.session_id = record.handle().session_id();
                session.native_continuity = record.handle().native_continuity();
                session
            })
            .collect::<Vec<_>>();
        (state.proof().clone(), state.list_with_lineage(0), chats)
    };
    let executable = crate::process::current_executable().map_err(|error| error.to_string())?;
    #[cfg(all(test, target_os = "linux"))]
    super::observe_fixture_startup("ordinary: publish Ready proof", None);
    ready::publish(ready_capture, &proof, &executable, &terminals, &chats)
}

/// Ordinary recovery already settled unproved runs and adopted any live
/// holders. Reconnect only the exact earlier registered conversation, then
/// publish the new owner's aliases before permitting cutover settlement.
#[cfg(target_os = "macos")]
pub(super) fn reconnect_selected_codex(host: &SharedHost) -> Result<(), String> {
    use crate::upgrade::handoff::{CODEX_RECONNECT_CONFIRMATION, RecoveredChat};

    let candidates = match crate::update::selected_reconnectable_codex() {
        Ok(candidates) if candidates.is_empty() => return Ok(()),
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(%error, "could not authenticate a pending Codex reconnect");
            return Ok(());
        }
    };
    // Ordinary settlement is intentionally optional without a registry.
    // Reopening an execution owner here requires that settlement to have run.
    if let Err(error) = agent_execution::registry(host) {
        tracing::warn!(%error, "cannot reconnect a Codex conversation without its execution registry");
        return Ok(());
    }
    let store = Store::discover()?;
    for evidence in candidates {
        let id = evidence.source.id;
        if host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .contains_key(&id)
        {
            continue;
        }
        // No window can connect until all of these are done, and the update
        // counts this long for each; see `selected_reconnect_allowance`.
        match chat::codex_reconnect::restore(host, &evidence.source, CODEX_RECONNECT_CONFIRMATION) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(session = %id, detail = %error.message,
                    "the selected update could not reconnect its saved Codex conversation");
                continue;
            }
        }
        let replacement = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let record = state
                .chats
                .get(&id)
                .ok_or("Reconnected Codex owner disappeared")?;
            let mut session = record.session();
            session.launch.session_id = record.handle().session_id();
            session.native_continuity = record.handle().native_continuity();
            session
        };
        store.record_recovered(&[RecoveredChat {
            evidence,
            replacement,
            aliases: Vec::new(),
        }])?;
    }
    Ok(())
}

/// Settle what agents were left doing by an earlier daemon. A committed
/// acceptance is not proof of provider delivery: until a restored actor
/// supplies exact run evidence, never authorize a resend, except of a run a
/// confirmed update stopped before its provider started it, which goes back
/// to its queue as the update's stop of its turns does, unless its
/// conversation's retained helper was not adopted and so may already have
/// it. With every earlier run settled, an agent whose pane records an
/// unadopted in-place reopen from an earlier boot follows its pane, so that
/// pane's view can open again; that repair is best effort and never holds
/// back startup.
fn settle_agents(host: &SharedHost, retained_runs: &super::model::Retained) -> Result<(), String> {
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    let Ok(registry) = agent_execution::registry(host) else {
        return Ok(());
    };
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    settle_in_registry(&mut registry, &boot, retained_runs)
}

#[cfg(target_os = "linux")]
pub(super) fn settle_reopened_model(
    host: &SharedHost,
    registry: &mut super::model::Registry,
) -> Result<(), String> {
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    let retained = chat::retained_actor::retained_runs(host);
    settle_in_registry(registry, &boot, &retained)
}

/// Has every chat of the service an update killed keep the permission mode it
/// had there, its agents open again in their conversations, and those whose
/// turns ended with it go on with them. What the ones whose providers stayed
/// were asked is followed to its end. Chats whose providers the service ran
/// itself open again once a window asks for them. `note` is where the update
/// wrote it all down. Nothing has opened a chat again yet, or sent it anything.
/// Chats that nothing else has the windows offer to resume are shown as cut off.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn continue_ended(host: &SharedHost, note: &std::path::Path) -> Result<(), String> {
    let hosted = crate::update::Hosted::read(note)
        .map_err(|error| format!("cannot read what the update noted of its chats: {error}"))?;
    if let Err(error) = agent_execution::continuation::owe_modes_had(host, &hosted.modes) {
        tracing::warn!(%error, "cannot save the permission modes chats had before the update");
    }
    if hosted.ended.is_empty() && hosted.names.is_empty() && hosted.stayed.is_empty() {
        return Ok(());
    }
    if !hosted.offered
        && let Some(unfinished) = host.services().unfinished()
    {
        for chat in &hosted.ended {
            unfinished.was_at_work(chat.id(), chat.provider, chat.conversation.clone());
        }
    }
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .ended_with_update
        .extend(hosted.names.iter().map(|ended| ended.chat));
    let registry = agent_execution::registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    for ended in &hosted.names {
        if let Err(error) = registry.name_ended_conversation(ended) {
            tracing::warn!(%error, chat = %ended.chat, "an agent that ended with the service before may not open again");
        }
    }
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    for chat in hosted.ended {
        if let Err(error) = registry.continue_ended_agent(chat.id(), chat.permission_mode(), now_ms)
        {
            tracing::warn!(%error, chat = %chat.id(), "an agent that ended with the service before won't go on by itself");
        }
    }
    for stayed in hosted.stayed {
        let mode = stayed.permission_mode.as_deref();
        if let Err(error) = registry.follow_codex_that_stayed(stayed.chat, mode, hosted.ended_ms) {
            tracing::warn!(%error, chat = %stayed.chat, "what an agent at work through the update answers may not be known");
        }
    }
    Ok(())
}

fn settle_in_registry(
    registry: &mut super::model::Registry,
    boot: &crate::model::BootId,
    retained_runs: &super::model::Retained,
) -> Result<(), String> {
    registry
        .interrupt_unproven_agent_runs_except(crate::chat::now_ms().unwrap_or(0), retained_runs)?;
    match registry.adopt_reopened_panes(boot) {
        Ok(0) => {}
        Ok(adopted) => {
            tracing::info!(
                adopted,
                "agents followed panes reopened in place before this boot"
            );
        }
        Err(error) => {
            tracing::warn!(%error, "agents left behind by an in-place reopen were not repaired");
        }
    }
    match registry.show_agents_in_panes_left_behind() {
        Ok(0) => {}
        Ok(changed) => {
            tracing::info!(changed, "panes followed their agents to a reopened chat");
        }
        Err(error) => {
            tracing::warn!(%error, "panes that their agents left behind were not repaired");
        }
    }
    Ok(())
}

/// Observe authenticated normal restoration without changing its adoption,
/// stopped histories or presentations. Stale optional history cannot hold the
/// current service in recovery-only mode.
pub(super) fn publish_archived_proof(host: &SharedHost) {
    let result = (|| -> Result<(), String> {
        let store = Store::discover()?;
        let daemon = crate::process::current_executable().map_err(|error| error.to_string())?;
        let Some(settled) = recovery::archived_discovery(&store.path, &daemon)? else {
            return Ok(());
        };
        // Clients are told that it is ready once this is done too.
        if host.lifecycle().startup_state_before_publication()
            != crate::terminal_ipc::StartupState::Ready
        {
            return Ok(());
        }
        let (serving, terminals, chats, aliases) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.startup_state_before_publication() != crate::terminal_ipc::StartupState::Ready
            {
                return Ok(());
            }
            (
                state.proof().clone(),
                state
                    .list_with_lineage(0)
                    .into_iter()
                    .map(recovery::proof_terminal_descriptor)
                    .collect::<Vec<_>>(),
                live_chat_descriptors(&state),
                state.upgrade_chats.clone(),
            )
        };
        recovery::verified::cold::publish(
            &store.path,
            &daemon,
            &settled,
            &serving,
            &terminals,
            &chats,
            &aliases,
        )
    })();
    if let Err(error) = result {
        tracing::warn!(%error, "optional archived recovery proof is unavailable; normal Ready restoration was kept");
    }
}

fn restore_recovered(
    host: &SharedHost,
    checkpoint: &std::path::Path,
    daemon: &std::path::Path,
    settled: recovery::AlreadyRecovered,
) -> Result<bool, String> {
    // Settlement proves the first receipt-bearing recovery already retained
    // its paused pages. A later close or prune must not be undone by replaying
    // that historical census. Only actual holders and current retention count.
    let ledger = crate::upgrade::floor::load()?;
    let preserved = settled
        .census
        .terminal_ids()
        .difference(&settled.paused_terminals.iter().copied().collect())
        .copied()
        .filter(|id| !ledger.blocks_id_except_source(*id, &settled.source))
        .collect();
    super::chat::retained_actor::reconcile_previous_boot_history(host)?;
    state::restore_orphaned_holders_preserving(host, &preserved)?;
    ensure_no_ambiguous_adoption(host)?;
    // This scans and authenticates current holders, including owners created
    // explicitly since the recovery. The historical census is not a live list.
    let preserved_chats = settled
        .census
        .chats
        .iter()
        .map(|chat| chat.id)
        .filter(|id| !settled.paused_chats.contains(id))
        .filter(|id| !ledger.blocks_id_except_source(*id, &settled.source))
        .collect();
    super::chat::restore_orphaned_native_preserving(host, &[], &preserved_chats)?;
    ensure_no_ambiguous_adoption(host)?;
    if host.lifecycle().taking_up().is_interrupted() {
        return Ok(true);
    }
    super::chat::retained_actor::reconcile_retired_actors(host)?;
    super::chat::retained_actor::reconcile_startup_losses(host)?;

    super::model::floor::restore_presentations(None)?;
    let retained_runs = super::chat::retained_actor::retained_runs(host);
    settle_agents(host, &retained_runs)?;
    ensure_no_ambiguous_adoption(host)?;
    let (serving, terminals, chats, aliases) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let chats = state
            .chats
            .values()
            .filter(|record| !record.handle().is_read_only_history())
            .map(|record| {
                let mut session = record.session();
                session.launch.session_id = record.handle().session_id();
                session.native_continuity = record.handle().native_continuity();
                session
            })
            .collect::<Vec<_>>();
        (
            state.proof().clone(),
            state
                .list_with_lineage(0)
                .into_iter()
                .map(recovery::proof_terminal_descriptor)
                .collect::<Vec<_>>(),
            chats,
            state.upgrade_chats.clone(),
        )
    };
    // Current ownership is freshly authenticated above. Failure to prove the
    // historical update inventory must not prevent remaining real owners from
    // serving after someone later closed a pane. The reader accepts only an
    // exact positive publication for this incarnation, never the old proof.
    if let Err(error) = recovery::verified::cold::publish(
        checkpoint, daemon, &settled, &serving, &terminals, &chats, &aliases,
    ) {
        tracing::warn!(%error, "the current service is available but the original update census remains unverified");
    }
    Ok(true)
}

/// Returns the settled record only for the startup carrying a validated receipt.
/// Ordinary startup keeps Prepared's existing refusal and replay guarantees.
pub(super) fn restore(host: &SharedHost) -> Result<Option<recovery::RecoveryRecord>, String> {
    let Some(mut record) = recovery::take_for_host()? else {
        return Ok(None);
    };
    let store = Store::discover()?;
    let checkpoint = store
        .load()?
        .ok_or("Acknowledged recovery checkpoint disappeared")?;
    if checkpoint.phase != crate::upgrade::handoff::Phase::Prepared
        || checkpoint.proof != record.source
    {
        return Err("Acknowledged recovery no longer names this Prepared checkpoint".into());
    }
    // This route must never call normal restore_upgrade: its terminal and
    // nonretained chat entries are recipe/replay authority only after Ready.
    for terminal in &checkpoint.carried {
        record.validate_continuity()?;
        if state::adopt_prepared_terminal(host, terminal) {
            record.adopted_terminals.push(terminal.source.id);
        }
        ensure_no_ambiguous_adoption(host)?;
    }
    for terminal in &checkpoint.terminals {
        record.validate_continuity()?;
        let original = Carried {
            source: terminal.source.clone(),
            previous_sources: terminal.previous_sources.clone(),
            relaunches: terminal.relaunches.clone(),
            options: terminal.options.clone(),
        };
        if state::adopt_prepared_terminal(host, &original) {
            record.adopted_terminals.push(terminal.source.id);
        }
        ensure_no_ambiguous_adoption(host)?;
    }
    for chat in &checkpoint.chats {
        record.validate_continuity()?;
        if !chat.source.native_continuity.retains_provider() {
            continue;
        }
        // restore_upgrade's retained branch authenticates and adopts the exact
        // still-running holder. It has no replacement-provider fallback.
        match super::chat::restore_upgrade(host, chat) {
            Ok(()) => record.adopted_chats.push(chat.source.id),
            Err(reason) => {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .native_adoption_failures
                    .remember_upgrade(chat, &reason);
                tracing::warn!(chat = %chat.source.id, %reason, "incomplete update retained its conversation for explicit recovery; no provider was launched");
            }
        }
        ensure_no_ambiguous_adoption(host)?;
    }
    // Retained native adoption may also install its paired terminal. Account
    // for actual published owners after all adoption, including those pairs.
    let (terminals, chats, successor, descriptors) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.listed_terminals().collect::<BTreeSet<_>>(),
            state.chats.keys().copied().collect::<BTreeSet<_>>(),
            state.proof().clone(),
            live_chat_descriptors(&state),
        )
    };
    record.adopted_terminals = terminals.iter().copied().collect();
    record.adopted_chats = chats.iter().copied().collect();
    record.adopted_chat_descriptors = descriptors;
    record.paused_terminals = record
        .census
        .terminal_ids()
        .difference(&terminals)
        .copied()
        .collect();
    record.paused_chats = record
        .census
        .chats
        .iter()
        .filter(|source| !chats.contains(&source.id))
        .map(|source| source.id)
        .collect();
    // Preserve every original pane. A paused native owner opens as recorded
    // history through the existing stop ledger; neither the crash scanner nor
    // a pane reattachment may launch its provider behind the user's back.
    let (census, fallback_pages) = record.recovery_census()?;
    let paused = paused_record(
        record.source.clone(),
        census.as_ref(),
        &record.paused_chats,
        record.paused_terminals.clone(),
    )?;
    paused.save_with_page_fallbacks(&fallback_pages)?;
    // A close performed by the already-approved floor can retire its managed
    // pane in the old registry. Restore that saved presentation, never its run.
    super::model::floor::restore_presentations(Some(&record.source))?;
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.pause_update_terminals(&record.paused_terminals);
        if record
            .adopted_terminals
            .iter()
            .any(|id| !state.terminals.contains_key(id))
            || record
                .adopted_chats
                .iter()
                .any(|id| !state.chats.contains_key(id))
        {
            return Err(
                "A recovered owner disappeared before its original pane inventory was verified"
                    .into(),
            );
        }
    }
    let retained_runs = super::chat::retained_actor::retained_runs(host);
    if let Ok(registry) = super::agent_execution::registry(host) {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .interrupt_unproven_agent_runs_except(
                crate::chat::now_ms().unwrap_or(0),
                &retained_runs,
            )?;
    }
    // Publish the same immutable issued-chat lineage used by ordinary Ready
    // restoration. Verification readers require the exact authenticated live
    // descriptor, so this journal grants neither adoption nor replay authority.
    let recovered = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        checkpoint
            .chats
            .iter()
            .filter_map(|chat| {
                let record = state.chats.get(&chat.source.id)?;
                let mut replacement = record.session();
                replacement.launch.session_id = record.handle().session_id();
                replacement.native_continuity = record.handle().native_continuity();
                Some(crate::upgrade::handoff::RecoveredChat {
                    evidence: chat.clone(),
                    replacement,
                    aliases: Vec::new(),
                })
            })
            .collect::<Vec<_>>()
    };
    store.record_recovered(&recovered)?;
    record.adopted_chat_descriptors = recovered
        .iter()
        .map(|entry| entry.replacement.clone())
        .collect();
    record.adopted_terminal_descriptors = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .list_with_lineage(0);
    // The superseding record preserves Prepared byte-for-byte. It records this
    // one adoption's result; it never grants a later plain start new authority.
    record.finish(&successor).map(Some)
}

pub(super) fn live_chat_descriptors(state: &state::HostState) -> Vec<crate::chat::Session> {
    state
        .chats
        .values()
        .filter(|record| !record.handle().is_read_only_history())
        .map(|record| {
            let mut session = record.session();
            session.launch.session_id = record.handle().session_id();
            session.native_continuity = record.handle().native_continuity();
            session
        })
        .collect()
}

fn paused_record(
    source: crate::model::HostSessionProof,
    census: &recovery::Census,
    paused_chats: &[crate::model::TerminalId],
    paused_terminals: Vec<crate::model::TerminalId>,
) -> Result<crate::upgrade::floor::Record, String> {
    let chats = census
        .chats
        .iter()
        .filter(|chat| paused_chats.contains(&chat.id))
        .cloned()
        .collect();
    let mut paused = crate::upgrade::floor::Record::new(source, chats, paused_terminals);
    for source in &paused.chats {
        let saved = census
            .snapshots
            .iter()
            .find(|saved| saved.source == *source)
            .cloned()
            .ok_or("The paused conversation lost its exact captured page")?;
        paused.snapshots.push(saved);
    }
    paused.aliases = census
        .aliases
        .iter()
        .filter(|alias| {
            paused
                .chats
                .iter()
                .any(|source| crate::upgrade::floor::same_allocation(source, alias))
        })
        .cloned()
        .collect();
    paused.presentations = census
        .presentations
        .iter()
        .filter(|presentation| paused.chats.contains(&presentation.session))
        .cloned()
        .collect();
    paused.confirm_captured_identities()?;
    Ok(paused)
}

/// Stops recovery when the whole restore is in doubt. A terminal held by
/// itself does not: its owner is adopted, and nothing after it depends on it.
fn ensure_no_ambiguous_adoption(host: &SharedHost) -> Result<(), String> {
    if let Some(reason) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .startup_recovery()
    {
        return Err(reason.to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::client::serve_fixture_user;
    use super::*;
    use crate::digest::sha256_hex;
    use crate::{
        chat::{self, Session},
        model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalId,
        },
    };
    use std::{fs, sync::Arc};

    fn seed_managed_pane(
        registry_path: &std::path::Path,
        directory: &std::path::Path,
        alias: &Session,
    ) -> (
        super::super::model::Registry,
        crate::workspace_model::views::Pane,
    ) {
        let agent = crate::agent_execution::Agent {
            id: crate::model::AgentId::new(),
            name: None,
            origin: crate::agent_execution::Origin::User,
            spec: crate::agent_execution::Spec {
                provider: alias.launch.provider,
                account: None,
                target: crate::agent_execution::Target {
                    repository: directory.to_owned(),
                    directory: directory.to_owned(),
                    placement: None,
                },
                surface: crate::agent_execution::Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: crate::workspace_model::views::Scope::Channel(crate::model::ChannelId::new()),
            session: Some(crate::agent_execution::HostedSession::Chat(alias.clone())),
            console: None,
            created_ms: 1,
            closed: false,
        };
        let pane = crate::workspace_model::views::Pane {
            id: crate::model::CardId::from_uuid(agent.id.as_uuid()),
            title: "Paused managed Codex".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: crate::model::CardKind::Chat(alias.clone()),
            scope: Some(directory.to_owned()),
        };
        let mut registry = super::super::model::Registry::at(registry_path).unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: directory.to_owned(),
                name: "Recovery fixture".into(),
                kind: Default::default(),
            })
            .unwrap();
        let crate::workspace_model::views::Scope::Channel(channel) = &agent.placement else {
            unreachable!()
        };
        registry
            .apply(&crate::workspace_model::ModelEdit::CreateChannel {
                id: *channel,
                repository: directory.to_owned(),
                title: "Paused Codex".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let db = rusqlite::Connection::open(registry_path).unwrap();
        db.execute(
            "INSERT INTO agents(id,origin,record,session_id,closed) VALUES(?1,'user',?2,?3,0)",
            rusqlite::params![
                agent.id.to_string(),
                serde_json::to_string(&agent).unwrap(),
                alias.id.to_string()
            ],
        )
        .unwrap();
        drop(db);
        registry
            .apply(&crate::workspace_model::ModelEdit::SeedView {
                scope: agent.placement.clone(),
                panes: vec![pane.clone()],
                closed: Vec::new(),
            })
            .unwrap();
        (registry, pane)
    }

    /// A daemon that cannot open its shared model still hosts terminals, as
    /// its entry point documents: ordinary startup passes over the retained
    /// receipts and losses only that model could commit, and becomes ready.
    #[test]
    fn ordinary_startup_without_the_shared_model_still_becomes_ready() {
        const ROOT: &str = "CAGENTS_STORELESS_STARTUP_TEST_ROOT";
        let Some(root) = std::env::var_os(ROOT) else {
            let root = tempfile::tempdir_in("/var/tmp").unwrap();
            for name in ["home", "run", "data", "config", "cache", "state"] {
                crate::secure_file::prepare_private_directory(&root.path().join(name)).unwrap();
            }
            let selector = std::thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env(ROOT, root.path())
                .env("HOME", root.path().join("home"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_RUNTIME_DIR", root.path().join("run"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        };
        assert!(
            crate::instance::project_dirs()
                .unwrap()
                .data_dir()
                .starts_with(&root)
        );
        // A directory where the store belongs: the store cannot be opened, and
        // the host never installs a model, as at a daemon's startup.
        let store = crate::instance::project_dirs()
            .unwrap()
            .data_dir()
            .join("workspace-model.sqlite3");
        std::fs::create_dir_all(&store).unwrap();
        assert!(model::Registry::open().is_err());
        let host = Arc::new(state::HostLock::new(state::HostState::new(
            HostSessionProof {
                host_session_id: "storeless-startup".into(),
                boot_id: "private-test-boot".into(),
                host_incarnation: "storeless".into(),
            },
        )));
        assert!(agent_execution::registry(&host).is_err());
        restore_ordinary(&host).unwrap();
        assert!(matches!(
            host.lock().unwrap().startup_state(),
            crate::terminal_ipc::StartupState::Ready
        ));
    }

    #[test]
    fn paused_record_never_learns_missing_identity_from_later_alias() {
        let proof = |epoch: &str| HostSessionProof {
            host_session_id: "snapshot-only-fixture".into(),
            boot_id: "private-test-boot".into(),
            host_incarnation: epoch.into(),
        };
        let source = Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec![],
                    working_directory: "/fixture".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof("source")),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        };
        let mut later = source.clone();
        later.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let census = recovery::Census {
            chats: vec![source.clone()],
            aliases: vec![later.clone()],
            snapshots: vec![crate::upgrade::floor::StoppedSnapshot {
                source: source.clone(),
                snapshot: Default::default(),
                limitation: None,
            }],
            ..Default::default()
        };
        let paused = paused_record(proof("source"), &census, &[source.id], vec![]).unwrap();
        assert_eq!(paused.chats, vec![source.clone()]);
        assert_eq!(paused.snapshots[0].source, source);
        assert!(paused.chats[0].launch.session_id.is_none());
        assert!(!paused.aliases.contains(&later));
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SettledCase {
        OrdinaryClose,
        CanonicalClose,
        MissingAdopted,
        CapturedIdentity,
    }

    #[test]
    fn settled_prepared_restart_restores_codex_history_without_provider_replay() {
        settled_restart_case(crate::agent::Provider::Codex, SettledCase::OrdinaryClose);
    }
    #[test]
    fn settled_prepared_restart_restores_claude_history_without_provider_replay() {
        settled_restart_case(crate::agent::Provider::Claude, SettledCase::OrdinaryClose);
    }
    #[test]
    fn settled_prepared_restart_never_recreates_closed_codex_history_before_archival() {
        settled_restart_case(crate::agent::Provider::Codex, SettledCase::CanonicalClose);
    }
    #[test]
    fn settled_prepared_restart_never_recreates_closed_claude_history_before_archival() {
        settled_restart_case(crate::agent::Provider::Claude, SettledCase::CanonicalClose);
    }
    #[test]
    fn settled_prepared_restart_never_turns_missing_adopted_codex_into_history() {
        settled_restart_case(crate::agent::Provider::Codex, SettledCase::MissingAdopted);
    }
    #[test]
    fn settled_prepared_restart_never_turns_missing_adopted_claude_into_history() {
        settled_restart_case(crate::agent::Provider::Claude, SettledCase::MissingAdopted);
    }

    #[test]
    fn settled_prepared_restart_binds_missing_identity_only_from_captured_page() {
        settled_restart_case(
            crate::agent::Provider::Claude,
            SettledCase::CapturedIdentity,
        );
    }

    /// An installation in `root` with one accepted update: its daemon, the
    /// update's job and the request it recorded.
    fn install_fixture(root: &std::path::Path) -> (std::path::PathBuf, String, Vec<u8>) {
        use std::os::unix::fs::PermissionsExt;
        let prefix = root.join("install");
        let bin = prefix.join("versions/0.1.3+local.settled/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            prefix.join(".cagents-install-root"),
            b"cagents install root",
        )
        .unwrap();
        for binary in ["cagents", "cagents-ui", "cagentsd"] {
            fs::write(bin.join(binary), b"private matched binary").unwrap();
        }
        let daemon_binary = bin.join("cagentsd");
        let updates = prefix.join(".update");
        crate::secure_file::prepare_private_directory(&updates).unwrap();
        let job = uuid::Uuid::new_v4().to_string();
        let request =
            serde_json::to_vec(&serde_json::json!({"Installed":{"root":bin.parent().unwrap()}}))
                .unwrap();
        let request_path = updates.join(format!("{job}.request"));
        fs::write(&request_path, &request).unwrap();
        fs::set_permissions(&request_path, fs::Permissions::from_mode(0o600)).unwrap();
        (daemon_binary, job, request)
    }

    fn settled_restart_case(provider_kind: crate::agent::Provider, case: SettledCase) {
        use std::os::unix::fs::PermissionsExt;

        const ROOT: &str = "CAGENTS_SETTLED_RESTART_TEST_ROOT";
        let root = if let Some(root) = std::env::var_os(ROOT) {
            std::path::PathBuf::from(root)
        } else {
            // Keep the short socket root and use its canonical path in durable evidence.
            let root = tempfile::tempdir_in(fs::canonicalize("/var/tmp").unwrap()).unwrap();
            for name in [
                "home", "run", "data", "config", "cache", "project", "codex", "claude",
            ] {
                crate::secure_file::prepare_private_directory(&root.path().join(name)).unwrap();
            }
            let selector = std::thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env(ROOT, root.path())
                .env("HOME", root.path().join("home"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_RUNTIME_DIR", root.path().join("run"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("CODEX_HOME", root.path().join("codex"))
                .env("CLAUDE_CONFIG_DIR", root.path().join("claude"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        };
        let hash = |bytes: &[u8]| sha256_hex(bytes);
        let proof = |epoch| HostSessionProof {
            host_session_id: HostSessionId::new("settled-restart"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(epoch),
        };
        let provider_dir = root.join("provider");
        crate::secure_file::prepare_private_directory(&provider_dir).unwrap();
        let provider = provider_dir.join(provider_kind.executable());
        let sentinel = root.join("provider-was-replayed");
        fs::write(
            &provider,
            b"#!/bin/sh\nprintf replayed > \"$CAGENTS_RECOVERY_SENTINEL\"\nexit 91\n",
        )
        .unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
        let mut source = Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: provider_kind,
                recipe: LaunchRecipe {
                    program: provider.to_string_lossy().into_owned(),
                    arguments: if provider_kind == crate::agent::Provider::Codex {
                        vec!["--remote".into(), "unix://".into()]
                    } else {
                        Vec::new()
                    },
                    working_directory: root.join("project"),
                    environment: [(
                        "CAGENTS_RECOVERY_SENTINEL".into(),
                        sentinel.to_string_lossy().into_owned(),
                    )]
                    .into(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof("source")),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: if provider_kind == crate::agent::Provider::Claude {
                chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
            } else {
                Default::default()
            },
        };
        if provider_kind == crate::agent::Provider::Codex {
            assert!(source.claim_owned_codex_listener(&root.join("run"), &proof("source")));
        }
        let alias = source.clone();
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        if provider_kind == crate::agent::Provider::Codex {
            source.native_continuity = chat::NativeContinuity::Durable {
                provider_version: "0.100.0".into(),
            };
        }
        let history_source = source.clone();
        if case == SettledCase::CapturedIdentity {
            source.launch.session_id = None;
        }
        let mut snapshots = recovery::SnapshotCapture::default();
        snapshots
            .push(
                source.clone(),
                chat::Snapshot {
                    session_id: history_source.launch.session_id.clone(),
                    title: Some("Paused across daemon restarts".into()),
                    items: vec![Arc::new(chat::Item {
                        id: "retained-page".into(),
                        role: chat::Role::Assistant,
                        content: chat::ItemContent::Text {
                            text: "The captured page survived".into(),
                            thinking: false,
                            phase: Default::default(),
                        },
                        started_at: None,
                        at: None,
                    })],
                    ..Default::default()
                },
            )
            .unwrap();
        let registry_path = crate::instance::project_dirs()
            .unwrap()
            .data_dir()
            .join("workspace-model.sqlite3");
        let (mut registry, pane) =
            seed_managed_pane(&registry_path, &root.join("project"), &source);
        let mut presentation =
            crate::upgrade::floor::Record::new(proof("source"), vec![source.clone()], Vec::new());
        registry.capture_update_floor(&mut presentation).unwrap();
        assert_eq!(presentation.aliases, vec![source.clone()]);
        assert_eq!(presentation.presentations[0].pane, pane);
        let census = recovery::Census {
            chats: vec![source.clone()],
            aliases: presentation.aliases,
            presentations: presentation.presentations,
            snapshots: snapshots.finish(),
            ..Default::default()
        };
        if case == SettledCase::MissingAdopted {
            // Model the descriptor B recorded by the completed first recovery.
            // No holder exists now; this evidence cannot manufacture history.
            let mut issued = source.clone();
            issued.proof = Some(proof("first-recovery"));
            assert!(
                registry
                    .adopt_authenticated_agent_session(
                        &[crate::agent_execution::HostedSession::Chat(source.clone())],
                        &crate::agent_execution::HostedSession::Chat(issued),
                    )
                    .unwrap()
            );
        } else {
            // The first recovery actually wrote this paused page before its
            // outcome became settled. Later startups may only read that page.
            let original = registry.agent_for_session(source.id).unwrap().unwrap();
            registry.close_agent(&original.origin, original.id).unwrap();
            paused_record(proof("source"), &census, &[source.id], Vec::new())
                .unwrap()
                .save()
                .unwrap();
            model::floor::restore_presentations(None).unwrap();
        }
        let original_agent = registry.agent_for_session(source.id).unwrap().unwrap();
        let Some(crate::agent_execution::HostedSession::Chat(latest_saved)) =
            &original_agent.session
        else {
            unreachable!()
        };
        let latest_saved = latest_saved.clone();
        assert_eq!(latest_saved.launch.session_id, source.launch.session_id);
        drop(registry);
        let store = Store::discover().unwrap();
        store
            .save(&crate::upgrade::handoff::Checkpoint::new(
                proof("source"),
                Vec::new(),
                Vec::new(),
                vec![crate::upgrade::handoff::Chat {
                    source: alias.clone(),
                    previous_sources: Vec::new(),
                    launch: source.launch.clone(),
                }],
            ))
            .unwrap();
        let checkpoint = fs::read(&store.path).unwrap();
        let checkpoint_hash = hash(&checkpoint);
        let (daemon_binary, job, request) = install_fixture(&root);
        let reviewed = crate::update::impact::DaemonImpact {
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: proof("source"),
                token: "reviewed-before-prepare".into(),
                inventory_generation: 1,
                live_terminals: 1,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: 100,
            },
            policy: crate::update::impact::Policy::WhenIdle,
            sessions: vec![crate::update::impact::SessionImpact {
                id: source.id,
                kind: crate::update::impact::SessionKind::NativeChat,
                title: "Paused Codex".into(),
                identity: hash(&serde_json::to_vec(&source).unwrap()),
                disposition: crate::update::impact::Disposition::Resumes,
                reason: "".into(),
                paired_input_pending: false,
                input_only_consent: None,
                interrupted_subagents: Vec::new(),
            }],
            blockers: Vec::new(),
        };
        let settled = serde_json::json!({
            "version":2, "job":job, "request_identity":hash(&serde_json::to_vec(&reviewed).unwrap()),
            "job_request_hash":hash(&request), "reviewed":reviewed, "source":proof("source"),
            "checkpoint_hash":checkpoint_hash, "census":census,
            "adopted_terminals":[],
            "adopted_chats":if case == SettledCase::MissingAdopted { vec![source.id] } else { vec![] },
            "adopted_chat_descriptors":if case == SettledCase::MissingAdopted { vec![latest_saved.clone()] } else { vec![] },
            "paused_terminals":[],
            "paused_chats":if case == SettledCase::MissingAdopted { vec![] } else { vec![source.id] },
            "settled":true, "successor":proof("first-recovery"),
            "target":daemon_binary, "target_hash":hash(&fs::read(&daemon_binary).unwrap()),
        });
        let outcome = store
            .path
            .with_file_name(format!("daemon-upgrade.recovery.{checkpoint_hash}.json"));
        let write_outcome = |value: &serde_json::Value| {
            fs::write(&outcome, serde_json::to_vec(value).unwrap()).unwrap();
            fs::set_permissions(&outcome, fs::Permissions::from_mode(0o600)).unwrap();
        };
        for changed in [
            "unsettled",
            "hash",
            "source",
            "inventory",
            "request",
            "target",
        ] {
            let mut invalid = settled.clone();
            match changed {
                "unsettled" => invalid["settled"] = false.into(),
                "hash" => invalid["checkpoint_hash"] = "0".repeat(64).into(),
                "source" => invalid["source"]["host_incarnation"] = "foreign".into(),
                "inventory" => {
                    invalid["adopted_chats"] = serde_json::json!([]);
                    invalid["paused_chats"] = serde_json::json!([]);
                }
                "request" => invalid["job_request_hash"] = "0".repeat(64).into(),
                "target" => invalid["target_hash"] = "0".repeat(64).into(),
                _ => unreachable!(),
            }
            write_outcome(&invalid);
            let host = Arc::new(state::HostLock::new(state::HostState::new(proof(
                "refused",
            ))));
            assert!(
                restore_settled_from(&host, &store.path, &daemon_binary).is_err(),
                "{changed}"
            );
            assert!(host.lock().unwrap().terminals.is_empty());
            assert!(host.lock().unwrap().chats.is_empty());
            assert!(!sentinel.exists());
            assert_eq!(fs::read(&store.path).unwrap(), checkpoint);
        }
        write_outcome(&settled);
        let mut retained = state::HostState::new(proof("retained"));
        retained.retain_startup_recovery("An original owner is still unresolved".into());
        let retained = Arc::new(state::HostLock::new(retained));
        let outcome_before = fs::read(&outcome).unwrap();
        assert!(restore_settled_from(&retained, &store.path, &daemon_binary).is_err());
        assert_eq!(fs::read(&store.path).unwrap(), checkpoint);
        assert_eq!(fs::read(&outcome).unwrap(), outcome_before);
        assert!(matches!(
            retained.lock().unwrap().startup_state(),
            crate::terminal_ipc::StartupState::Retained { .. }
        ));
        assert!(!sentinel.exists());
        let mut restoring = state::HostState::new(proof("restoring"));
        restoring.await_startup_for_test(TerminalId::new());
        let restoring = Arc::new(state::HostLock::new(restoring));
        assert!(restore_settled_from(&restoring, &store.path, &daemon_binary).is_err());
        assert_eq!(fs::read(&store.path).unwrap(), checkpoint);
        assert_eq!(fs::read(&outcome).unwrap(), outcome_before);
        assert!(matches!(
            restoring.lock().unwrap().startup_state(),
            crate::terminal_ipc::StartupState::Restoring { .. }
        ));
        assert!(!sentinel.exists());
        let requested = latest_saved;
        let mut initial = state::HostState::new(proof("cold-start"));
        initial.install_model(super::super::model::Registry::open().unwrap());
        let host = Arc::new(state::HostLock::new(initial));
        assert!(restore_settled_from(&host, &store.path, &daemon_binary).unwrap());
        assert!(matches!(
            host.lock().unwrap().startup_state(),
            crate::terminal_ipc::StartupState::Ready
        ));
        assert!(host.lock().unwrap().chats.is_empty());
        assert_eq!(fs::read(&store.path).unwrap(), checkpoint);
        assert_eq!(fs::read(&outcome).unwrap(), outcome_before);
        if case == SettledCase::MissingAdopted {
            assert!(
                crate::upgrade::floor::load()
                    .unwrap()
                    .resume_source(&requested)
                    .is_none()
            );
            assert!(crate::upgrade::floor::snapshot(&history_source).is_err());
            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            let server_host = host.clone();
            let server = std::thread::spawn(move || serve_fixture_user(server, 1, server_host));
            let failure = match chat::client::ClientHandle::fixture_restore(client, requested) {
                Err(failure) => failure,
                Ok(_) => panic!("a missing adopted owner cannot manufacture a paused page"),
            };
            assert_eq!(failure.recovery, chat::Recovery::Retry);
            server.join().unwrap();
            assert!(crate::upgrade::floor::load().unwrap().records.is_empty());
            assert!(crate::upgrade::floor::snapshot(&history_source).is_err());
            assert_eq!(fs::read(&store.path).unwrap(), checkpoint);
            assert_eq!(fs::read(&outcome).unwrap(), outcome_before);
            assert!(!sentinel.exists());
            return;
        }
        assert_eq!(
            crate::upgrade::floor::load()
                .unwrap()
                .resume_source(&requested),
            Some(&history_source)
        );
        assert_eq!(
            crate::upgrade::floor::snapshot(&history_source)
                .unwrap()
                .source,
            history_source
        );

        // A different confirmed thread cannot borrow the captured page even
        // when all other fields match the exact captured descriptor A.
        let mut wrong_thread = requested.clone();
        wrong_thread.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(
            crate::upgrade::floor::load()
                .unwrap()
                .resume_source(&wrong_thread)
                .is_none()
        );
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = std::thread::spawn(move || serve_fixture_user(server, 2, server_host));
        let expected = if provider_kind == crate::agent::Provider::Codex {
            assert!(matches!(
                wrong_thread.native_continuity,
                chat::NativeContinuity::Durable { .. }
            ));
            // This conflicting thread cannot borrow the paused page or clear
            // the old allocation's update fence by retrying the same source.
            chat::Recovery::Blocked
        } else {
            chat::Recovery::Retry
        };
        let failure = match chat::client::ClientHandle::fixture_restore(client, wrong_thread) {
            Err(failure) => failure,
            Ok(_) => panic!("a different thread must not display the captured page"),
        };
        assert_eq!(failure.recovery, expected, "{}", failure.message);
        if provider_kind == crate::agent::Provider::Codex {
            assert!(failure.message.ends_with(
                "This conversation was stopped for the update; its earlier provider is not attached"
            ));
        }
        server.join().unwrap();
        assert!(host.lock().unwrap().chats.is_empty());
        assert!(!sentinel.exists());

        // Restore returns once the paused page's reader is running, before it
        // applies its saved frame. Hold the reader there so this test always
        // observes that interleaving rather than only on a busy host (#2964).
        let release_reader = crate::chat::runtime::hold_history_reader(&root.join("project"));
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = std::thread::spawn(move || serve_fixture_user(server, 1, server_host));
        let client =
            chat::client::ClientHandle::fixture_restore(client, requested.clone()).unwrap();
        assert_eq!(
            client.session().launch.session_id,
            history_source.launch.session_id
        );
        assert_eq!(client.session().proof, Some(proof("cold-start")));
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let unapplied = handle.snapshot(None).unwrap();
        assert!(
            !unapplied.exited && unapplied.read_only_reason.is_none(),
            "the held reader applied its saved frame before release"
        );
        drop(release_reader);
        // The frame ends with the reader's exit; wait for that, then check
        // everything the frame carries.
        let page = crate::test_timing::wait_for(
            "the paused page's reader to apply its saved frame",
            || handle.snapshot(None).filter(|page| page.exited),
        );
        assert!(page.read_only_reason.is_some(), "{:?}", page.error);
        assert!(page.items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "The captured page survived")));
        assert!(handle.is_read_only_history() && !handle.owns_work());
        assert!(!sentinel.exists());
        let archived = if matches!(
            case,
            SettledCase::OrdinaryClose | SettledCase::CapturedIdentity
        ) {
            let verified = recovery::classify_retained_prepared(&store.path, &daemon_binary)
                .unwrap()
                .unwrap();
            verified
                .archive_completed(&proof("cold-start"), &[], &[], &[], &[source.id])
                .unwrap();
            assert!(!store.path.exists());
            let archived = recovery::archived_proof(&store.path, &daemon_binary)
                .unwrap()
                .unwrap();
            assert_eq!(fs::read(&archived.archive_path).unwrap(), checkpoint);
            Some(archived)
        } else {
            None
        };
        assert_eq!(fs::read(&outcome).unwrap(), outcome_before);
        let registry = super::super::model::Registry::open().unwrap();
        assert_eq!(
            registry.agent_for_session(source.id).unwrap(),
            Some(original_agent.clone())
        );
        let ledger = crate::upgrade::floor::load().unwrap();
        assert_eq!(ledger.records[0].presentations[0].pane, pane);
        assert!(ledger.records[0].presentations[0].restored);
        drop(registry);
        handle.close().unwrap();
        drop(handle);
        drop(client);
        server.join().unwrap();
        drop(host);

        // This is a genuine user close after seeing the paused history, using
        // the production transaction that retires its canonical managed pane.
        let mut registry = super::super::model::Registry::open().unwrap();
        let closed = registry
            .close_agent(&original_agent.origin, original_agent.id)
            .unwrap();
        assert!(closed.closed);
        let after_close = registry.model().unwrap();
        let closed_view = after_close
            .views
            .iter()
            .find(|view| view.scope == original_agent.placement)
            .unwrap();
        assert!(closed_view.retired.contains(&pane.id));
        assert!(
            after_close
                .views
                .iter()
                .all(|view| view.panes.iter().all(|saved| saved.id != pane.id))
        );
        drop(registry);
        // The history exists until ordinary startup's production pruning pass.
        assert!(crate::upgrade::floor::snapshot(&history_source).is_ok());
        if case == SettledCase::CanonicalClose {
            // Production pruning removes the genuinely closed paused page.
            // The still-canonical settled Prepared file must never recreate it.
            model::floor::restore_presentations(None).unwrap();
            assert!(crate::upgrade::floor::load().unwrap().records.is_empty());
            assert!(crate::upgrade::floor::snapshot(&history_source).is_err());
            let mut initial = state::HostState::new(proof("closed-canonical-restart"));
            initial.install_model(super::super::model::Registry::open().unwrap());
            let host = Arc::new(state::HostLock::new(initial));
            assert!(restore_settled_from(&host, &store.path, &daemon_binary).unwrap());
            assert!(matches!(
                host.lock().unwrap().startup_state(),
                crate::terminal_ipc::StartupState::Ready
            ));
            assert!(host.lock().unwrap().chats.is_empty());
            let registry = super::super::model::Registry::open().unwrap();
            assert_eq!(registry.agent(original_agent.id).unwrap(), closed);
            let model = registry.model().unwrap();
            assert!(
                model
                    .views
                    .iter()
                    .all(|view| view.panes.iter().all(|saved| saved.id != pane.id))
            );
            assert!(
                model
                    .views
                    .iter()
                    .find(|view| view.scope == original_agent.placement)
                    .unwrap()
                    .retired
                    .contains(&pane.id)
            );
            assert!(crate::upgrade::floor::load().unwrap().records.is_empty());
            assert!(
                crate::upgrade::floor::load()
                    .unwrap()
                    .resume_source(&requested)
                    .is_none()
            );
            assert!(crate::upgrade::floor::snapshot(&history_source).is_err());
            assert_eq!(fs::read(&store.path).unwrap(), checkpoint);
            assert_eq!(fs::read(&outcome).unwrap(), outcome_before);
            assert!(!sentinel.exists());
            return;
        }
        let archived = archived.unwrap();
        let archived_checkpoint = fs::read(&archived.archive_path).unwrap();
        let archived_retirement = fs::read(&archived.retirement_path).unwrap();
        let ready_outcome = store
            .path
            .with_file_name("daemon-upgrade.ready-outcome.json");
        let active_pointer = store
            .path
            .with_file_name("daemon-upgrade.retirement-active.json");
        let active_before = fs::read(&active_pointer).unwrap();
        for (previous, epoch, stale_pointer) in [
            ("cold-start", "closed-restart-one", "future-version"),
            (
                "closed-restart-one",
                "closed-restart-two",
                "missing-payload",
            ),
        ] {
            // Only the optional route is stale. The original outcome,
            // retirement and archived checkpoint remain byte-identical.
            let mut stale: serde_json::Value = serde_json::from_slice(&active_before).unwrap();
            stale["target"] = serde_json::to_value(std::env::current_exe().unwrap()).unwrap();
            match stale_pointer {
                "future-version" => stale["version"] = serde_json::json!(999),
                "missing-payload" => stale["retirement_hash"] = serde_json::json!("0".repeat(64)),
                _ => unreachable!(),
            }
            fs::write(&active_pointer, serde_json::to_vec(&stale).unwrap()).unwrap();
            let mut ready = crate::upgrade::handoff::Checkpoint::new(
                proof(previous),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            );
            ready.phase = crate::upgrade::handoff::Phase::Ready;
            store.save(&ready).unwrap();
            let mut initial = state::HostState::new(proof(epoch));
            initial.install_model(super::super::model::Registry::open().unwrap());
            let host = Arc::new(state::HostLock::new(initial));
            restore_ordinary(&host).unwrap();
            assert!(matches!(
                host.lock().unwrap().startup_state(),
                crate::terminal_ipc::StartupState::Ready
            ));
            assert!(host.lock().unwrap().chats.is_empty());
            assert!(host.lock().unwrap().terminals.is_empty());
            assert!(
                !store.path.exists(),
                "ordinary Ready restoration consumes its own checkpoint"
            );
            let published: serde_json::Value =
                serde_json::from_slice(&fs::read(&ready_outcome).unwrap()).unwrap();
            assert_eq!(
                published["serving"],
                serde_json::to_value(proof(epoch)).unwrap()
            );
            assert_eq!(published["partitions"], serde_json::json!([]));
            let registry = super::super::model::Registry::open().unwrap();
            assert_eq!(registry.agent(original_agent.id).unwrap(), closed);
            assert!(registry.agent_for_session(source.id).unwrap().is_none());
            let model = registry.model().unwrap();
            assert!(
                model
                    .views
                    .iter()
                    .all(|view| view.panes.iter().all(|saved| saved.id != pane.id))
            );
            assert!(
                model
                    .views
                    .iter()
                    .find(|view| view.scope == original_agent.placement)
                    .unwrap()
                    .retired
                    .contains(&pane.id)
            );
            assert!(crate::upgrade::floor::load().unwrap().records.is_empty());
            assert!(
                crate::upgrade::floor::load()
                    .unwrap()
                    .resume_source(&requested)
                    .is_none()
            );
            assert!(
                crate::upgrade::floor::snapshot(&history_source).is_err(),
                "closed paused page must not be recreated from archived metadata"
            );
            assert_eq!(
                fs::read(&archived.archive_path).unwrap(),
                archived_checkpoint
            );
            assert_eq!(
                fs::read(&archived.retirement_path).unwrap(),
                archived_retirement
            );
            assert_eq!(fs::read(&outcome).unwrap(), outcome_before);
            assert!(!sentinel.exists());
            fs::write(&active_pointer, &active_before).unwrap();
            assert_eq!(fs::read(&active_pointer).unwrap(), active_before);
        }
    }

    #[test]
    fn captured_unnamed_managed_codex_pane_attaches_as_history_without_executing_its_provider() {
        const ROOT: &str = "CAGENTS_RECOVERY_HISTORY_TEST_ROOT";
        let root = if let Some(root) = std::env::var_os(ROOT) {
            std::path::PathBuf::from(root)
        } else {
            let root = tempfile::tempdir_in("/var/tmp").unwrap();
            for name in [
                "home", "run", "data", "config", "cache", "project", "codex", "claude",
            ] {
                crate::secure_file::prepare_private_directory(&root.path().join(name)).unwrap();
            }
            let selector = std::thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env(ROOT, root.path())
                .env("HOME", root.path().join("home"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_RUNTIME_DIR", root.path().join("run"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("CODEX_HOME", root.path().join("codex"))
                .env("CLAUDE_CONFIG_DIR", root.path().join("claude"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        };
        let proof = |epoch| HostSessionProof {
            host_session_id: HostSessionId::new("recovery-history"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new(epoch),
        };
        let mut source = Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "/must-not-execute-a-recovery-provider".into(),
                    arguments: vec!["--remote".into(), "unix://".into()],
                    working_directory: root.join("project"),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof("old")),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        assert!(source.claim_owned_codex_listener(&root.join("run"), &proof("old")));
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let mut captured = recovery::SnapshotCapture::default();
        captured
            .push(
                source.clone(),
                chat::Snapshot {
                    session_id: source.launch.session_id.clone(),
                    title: Some("Captured before prepare".into()),
                    items: vec![Arc::new(chat::Item {
                        id: "saved-answer".into(),
                        role: chat::Role::Assistant,
                        content: chat::ItemContent::Text {
                            text: "The original turn remains visible".into(),
                            thinking: false,
                            phase: Default::default(),
                        },
                        started_at: None,
                        at: None,
                    })],
                    ..Default::default()
                },
            )
            .unwrap();
        let mut alias = source.clone();
        alias.launch.session_id = None;
        let (registry, pane) = seed_managed_pane(
            &root.join("registry.sqlite3"),
            &root.join("project"),
            &alias,
        );
        let agent = registry.agent_for_session(source.id).unwrap().unwrap();
        let mut presentation =
            crate::upgrade::floor::Record::new(proof("old"), vec![source.clone()], Vec::new());
        registry.capture_update_floor(&mut presentation).unwrap();
        assert_eq!(presentation.aliases, vec![alias.clone()]);
        assert_eq!(presentation.presentations.len(), 1);
        let census = recovery::Census {
            chats: vec![source.clone()],
            snapshots: captured.finish(),
            aliases: presentation.aliases,
            presentations: presentation.presentations,
            ..Default::default()
        };
        let paused = paused_record(proof("old"), &census, &[source.id], Vec::new()).unwrap();
        assert_eq!(paused.presentations[0].pane, pane);
        // Retained-owner adoption precedes paused ledger publication during
        // real recovery. Its canonical pane lineage check reads this same
        // index before the newly paused conversations have been recorded.
        let mut adopted = source.clone();
        adopted.proof = Some(proof("new"));
        let _ = chat::is_upgrade_recovery(&source, &adopted);
        let before = crate::upgrade::floor::load().unwrap();
        assert!(before.resume_source(&alias).is_none());
        paused.save().unwrap();
        assert!(before.resume_source(&alias).is_none());
        assert_eq!(
            crate::upgrade::floor::load().unwrap().resume_source(&alias),
            Some(&source)
        );
        let ledger = crate::upgrade::floor::load().unwrap();
        assert_eq!(ledger.resume_source(&alias), Some(&source));
        assert_eq!(ledger.records[0].presentations[0].pane, pane);
        let mut initial = state::HostState::new(proof("new"));
        initial.install_model(registry);
        let host = Arc::new(state::HostLock::new(initial));
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = std::thread::spawn(move || serve_fixture_user(server, 1, server_host));
        let client = match chat::client::ClientHandle::fixture_restore(client, alias.clone()) {
            Ok(client) => client,
            Err(failure) => {
                host.lock().unwrap().register_client(2);
                let underlying = super::super::chat::upgrade_resolution::resolve(&host, 2, &alias);
                panic!(
                    "real client restore failed: {failure:?}; direct resolution: {underlying:?}"
                );
            }
        };
        assert_eq!(client.session().launch.session_id, source.launch.session_id);
        let resolved = client.session();
        let reader = crate::workspace_model::views::Pane {
            kind: crate::model::CardKind::Chat(resolved.clone()),
            ..pane.clone()
        };
        let mut model = crate::workspace_model::WorkspaceModel {
            agents: vec![agent.clone()],
            views: vec![crate::workspace_model::views::View {
                scope: agent.placement.clone(),
                revision: 2,
                panes: vec![reader.clone()],
                retired: Vec::new(),
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        let index = crate::workspace_model::views::ManagedDisplayIndex::new(&model);
        let reads = crate::upgrade::floor::index_reads_for_test();
        for _ in 0..100 {
            assert!(index.permits_projection(&agent, &reader));
            assert_eq!(index.resolve(&agent).unwrap().pane, Some(reader.clone()));
        }
        assert_eq!(crate::upgrade::floor::index_reads_for_test(), reads);
        for changed in [
            Session {
                proof: None,
                ..resolved.clone()
            },
            Session {
                launch: chat::Launch {
                    session_id: Some(uuid::Uuid::new_v4().to_string()),
                    ..resolved.launch.clone()
                },
                ..resolved.clone()
            },
            Session {
                launch: chat::Launch {
                    recipe: LaunchRecipe {
                        program: "/different-provider".into(),
                        ..resolved.launch.recipe.clone()
                    },
                    ..resolved.launch.clone()
                },
                ..resolved.clone()
            },
        ] {
            let changed = crate::workspace_model::views::Pane {
                kind: crate::model::CardKind::Chat(changed),
                ..reader.clone()
            };
            assert!(!index.permits_projection(&agent, &changed));
        }
        let mut uncaptured = agent.clone();
        if let Some(crate::agent_execution::HostedSession::Chat(session)) = &mut uncaptured.session
        {
            session.launch.recipe.program = "/uncaptured-provider".into();
        }
        assert!(!index.permits_projection(&uncaptured, &reader));
        model.views.push(crate::workspace_model::views::View {
            scope: crate::workspace_model::views::Scope::Channel(crate::model::ChannelId::new()),
            revision: 1,
            panes: vec![reader.clone()],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });
        let ambiguous = crate::workspace_model::views::ManagedDisplayIndex::new(&model);
        assert!(!ambiguous.permits_projection(&agent, &reader));
        assert!(ambiguous.resolve(&agent).is_none());
        assert_eq!(
            agent.session,
            Some(crate::agent_execution::HostedSession::Chat(alias.clone()))
        );
        let handle = host.lock().unwrap().chats[&source.id].handle();
        // The reader applies its frame's read-only reason before its exit,
        // so wait for the exit, which ends the frame (#2964).
        let snapshot = crate::test_timing::wait_for(
            "the paused history reader to apply its saved frame",
            || handle.snapshot(None).filter(|snapshot| snapshot.exited),
        );
        assert!(snapshot.read_only_reason.is_some(), "{:?}", snapshot.error);
        assert_eq!(snapshot.title.as_deref(), Some("Captured before prepare"));
        assert!(
            snapshot
                .read_only_reason
                .as_deref()
                .unwrap()
                .contains("Paused after an incomplete update")
        );
        assert!(snapshot.items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "The original turn remains visible")));
        assert!(handle.is_read_only_history());
        assert!(!handle.owns_work());
        assert_eq!(snapshot.session_id, source.launch.session_id);
        assert!(!fs::exists("/must-not-execute-a-recovery-provider").unwrap());
        handle.close().unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    fn show_cards(
        registry: &mut super::super::model::Registry,
        root: &std::path::Path,
        cards: Vec<crate::model::CardKind>,
    ) {
        use crate::workspace_model::{
            ModelEdit,
            views::{Pane, Scope},
        };
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.to_owned(),
                name: "reboot".into(),
                kind: Default::default(),
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Worktree {
                    repository: root.to_owned(),
                    path: root.to_owned(),
                },
                closed: Vec::new(),
                panes: cards
                    .into_iter()
                    .map(|kind| Pane {
                        id: crate::model::CardId::new(),
                        title: "Session".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        scope: Some(root.to_owned()),
                        kind,
                    })
                    .collect(),
            })
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    fn cards(host: &SharedHost) -> Vec<crate::model::CardKind> {
        host.lock()
            .unwrap()
            .read_model()
            .unwrap()
            .views
            .into_iter()
            .flat_map(|view| view.panes)
            .map(|pane| pane.kind)
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn shell_terminal(
        root: &std::path::Path,
        source: &HostSessionProof,
    ) -> crate::model::TerminalSession {
        crate::model::TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: LaunchRecipe::shell(root.to_owned()).unwrap(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: source.host_session_id.clone(),
                boot_id: source.boot_id.clone(),
                host_incarnation: source.host_incarnation.clone(),
            },
        }
    }

    /// `terminal` as it was after a new conversation started in it.
    #[cfg(target_os = "linux")]
    fn with_new_hint(terminal: &crate::model::TerminalSession) -> crate::model::TerminalSession {
        let mut hinted = terminal.clone();
        hinted.resume_hint = crate::model::agent_recovery::hint_from_launch(&LaunchRecipe {
            program: "claude".into(),
            arguments: vec!["--resume".into(), uuid::Uuid::new_v4().to_string()],
            ..terminal.launch.clone()
        });
        assert!(hinted.resume_hint.is_some());
        hinted
    }

    /// How restore refuses a Prepared checkpoint whose update didn't finish.
    #[cfg(target_os = "linux")]
    const NOT_SETTLED: &str = "no matching settled recovery record";

    /// A claim on this fixture's data as an earlier boot of `computer`, or of
    /// this one, left it.
    #[cfg(target_os = "linux")]
    fn claim_after_reboot(runtime: &std::path::Path, computer: Option<&str>) -> StateClaim {
        use crate::instance::state_claim;
        let claim =
            || state_claim::claim_daemon_state(&runtime.join("cagentsd.lock"), "session").unwrap();
        claim().serving().unwrap();
        let path = state_claim::claims_directory().unwrap().join("daemon.lock");
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["boot"] = "earlier-boot".into();
        if let Some(computer) = computer {
            record["computer"] = computer.into();
        }
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        claim()
    }

    /// A power cut can leave the checkpoint at any point of an update. The next
    /// boot must serve, with every ID the checkpoint alone recorded either on
    /// its pane or named to the person. That holds too when the daemon refused
    /// and a person set the checkpoint aside.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_reboot_during_an_update_starts_and_accounts_for_every_conversation() {
        use crate::{
            agent::Provider,
            chat::NativeContinuity,
            model::CardKind,
            upgrade::handoff::{Carried, Chat, Checkpoint, Phase, Store},
        };
        if !super::super::state::tests::upgrade_fixture_in_fresh_process() {
            return;
        }
        let proof = |boot: &str, name: &str| HostSessionProof {
            host_session_id: HostSessionId::new(name),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(name),
        };
        let runtime = tempfile::tempdir().unwrap();
        for (archived, (phase, by_hand)) in [
            (Phase::Prepared, false),
            (Phase::Ready, false),
            (Phase::Restoring, false),
            (Phase::Prepared, true),
            (Phase::Ready, true),
            (Phase::Restoring, true),
        ]
        .into_iter()
        .enumerate()
        {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let old = proof("earlier-boot", "source");
            let chat = || Session {
                id: TerminalId::new(),
                launch: chat::Launch {
                    provider: Provider::Claude,
                    recipe: LaunchRecipe {
                        program: "claude".into(),
                        arguments: Vec::new(),
                        working_directory: root.clone(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(old.clone()),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: NativeContinuity::RetainedClaudeActor {
                    protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
                },
            };
            let named = |source: &Session| {
                let mut launch = source.launch.clone();
                launch.session_id = Some(uuid::Uuid::new_v4().to_string());
                launch
            };
            let (shown, moved_on) = (chat(), chat());
            let (shown_launch, moved_on_launch) = (named(&shown), named(&moved_on));
            let mut codex = chat();
            codex.launch.provider = Provider::Codex;
            codex.launch.recipe.program = "codex".into();
            codex.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
            codex.native_continuity = NativeContinuity::ReconnectOnly;
            assert!(codex.claim_owned_codex_listener(&root, &old));
            let codex_launch = named(&codex);
            let mut other = moved_on.clone();
            other.proof = None;
            let terminal = shell_terminal(&root, &old);
            let hinted = with_new_hint(&terminal);
            let mut checkpoint = Checkpoint::new(
                old.clone(),
                Vec::new(),
                vec![Carried {
                    source: hinted.clone(),
                    previous_sources: Vec::new(),
                    relaunches: Vec::new(),
                    options: Default::default(),
                }],
                [
                    (&shown, &shown_launch),
                    (&moved_on, &moved_on_launch),
                    (&codex, &codex_launch),
                ]
                .into_iter()
                .map(|(source, launch)| Chat {
                    source: source.clone(),
                    previous_sources: Vec::new(),
                    launch: launch.clone(),
                })
                .collect(),
            );
            checkpoint.phase = phase;
            checkpoint.preserve_carried = true;
            let store = Store::discover().unwrap();
            store.save(&checkpoint).unwrap();

            let mut registry =
                super::super::model::Registry::at(&root.join("model.sqlite3")).unwrap();
            show_cards(
                &mut registry,
                &root,
                vec![
                    CardKind::Terminal(terminal),
                    CardKind::Chat(shown.clone()),
                    CardKind::Chat(other.clone()),
                    CardKind::Chat(codex.clone()),
                ],
            );
            let mut state = state::HostState::new(proof("this-boot", "successor"));
            state.install_model(registry);
            let host = Arc::new(state::HostLock::new(state));

            let left = std::fs::read(&store.path).unwrap();
            let decided = set_aside_ended_by_reboot(&host, None);
            if phase == Phase::Ready {
                assert!(
                    matches!(decided, Err(HostError::UpdateFromAnotherBoot)),
                    "the terminal is gone, so a replay can't succeed: {decided:?}"
                );
            } else {
                assert!(!decided.unwrap(), "{phase:?}: restore decides");
            }
            if phase == Phase::Prepared {
                let refusal = restore_settled(&host).unwrap_err();
                assert!(refusal.contains(NOT_SETTLED), "{refusal}");
            }
            let claim = claim_after_reboot(runtime.path(), Some("another computer"));
            assert!(
                matches!(
                    set_aside_ended_by_reboot(&host, Some(&claim)),
                    Err(HostError::UpdateFromAnotherBoot)
                ),
                "{phase:?}"
            );
            drop(claim);
            assert_eq!(std::fs::read(&store.path).unwrap(), left);
            assert!(store.set_aside().sources.is_empty());
            assert!(host.lock().unwrap().chats.is_empty());
            assert!(host.lock().unwrap().terminals.is_empty());
            if by_hand {
                if phase == Phase::Ready {
                    // As the window's button does.
                    let refused = crate::upgrade::RefusedUpdate::from_another_boot().unwrap();
                    refused.unwrap().abandon().unwrap();
                } else {
                    crate::upgrade::abandon(crate::upgrade::RunningAgents::Refuse).unwrap();
                }
                assert_eq!(store.set_aside().abandoned, [old]);
            }
            let claim = claim_after_reboot(runtime.path(), None);
            assert_eq!(
                set_aside_ended_by_reboot(&host, Some(&claim)).unwrap(),
                !by_hand,
                "{phase:?}"
            );
            assert!(!restore_settled(&host).unwrap(), "{phase:?}");
            restore_ordinary_with_process_fixture(&host, &root).unwrap();
            super::super::save_abandoned_identities(&host);

            assert!(host.lock().unwrap().chats.is_empty());
            assert!(host.lock().unwrap().terminals.is_empty());
            assert!(store.load().unwrap().is_none());
            assert_eq!(
                store.abandoned_checkpoints().unwrap().count(),
                archived + 1,
                "{phase:?}"
            );
            let mut learned = shown.clone();
            learned.launch = shown_launch;
            let mut learned_codex = codex.clone();
            learned_codex.launch = codex_launch;
            let expected = vec![
                CardKind::Terminal(hinted),
                CardKind::Chat(learned),
                CardKind::Chat(other),
                CardKind::Chat(learned_codex),
            ];
            assert_eq!(cards(&host), expected, "{phase:?}");
            let told = store.unattached().unwrap();
            assert!(
                !told
                    .iter()
                    .any(|told| [shown.id, codex.id].contains(&told.id)),
                "{phase:?}"
            );
            let told: Vec<_> = told.iter().filter(|told| told.id == moved_on.id).collect();
            assert_eq!(told.len(), 1, "{phase:?}");
            assert_eq!(told[0].conversation, moved_on_launch.session_id);
            assert!(store.set_aside().sources.is_empty(), "{phase:?}");

            // A later start of this boot reads the archives again.
            claim.serving().unwrap();
            assert!(!set_aside_ended_by_reboot(&host, None).unwrap());
            super::super::save_abandoned_identities(&host);
            assert_eq!(cards(&host), expected, "{phase:?}");
        }
    }

    /// A lost terminal fails a replay only after conversations restarted. What
    /// can still be replayed must be.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_replay_that_lost_a_terminal_to_a_reboot_is_refused_before_it_starts_anything() {
        use crate::{
            agent::Provider,
            chat::NativeContinuity,
            upgrade::handoff::{Carried, Chat, Checkpoint, Phase, Store},
        };
        use std::os::unix::fs::PermissionsExt;
        if !super::super::state::tests::upgrade_fixture_in_fresh_process() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for name in ["provider", "run"] {
            crate::secure_file::prepare_private_directory(&root.join(name)).unwrap();
        }
        let (program, started) = (root.join("provider/codex"), root.join("started"));
        fs::write(
            &program,
            format!("#!/bin/sh\n: > '{}'\nexit 91\n", started.display()),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let proof = |boot: &str, name: &str| HostSessionProof {
            host_session_id: HostSessionId::new(name),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(name),
        };
        let start = |name: &str| {
            let mut state = state::HostState::new(proof("this-boot", name));
            state.install_model(
                super::super::model::Registry::at(&root.join(format!("{name}.sqlite3"))).unwrap(),
            );
            Arc::new(state::HostLock::new(state))
        };
        let checkpoint = |boot: &str, carries_terminal: bool| {
            let source = proof(boot, "source");
            let mut codex = Session {
                id: TerminalId::new(),
                launch: chat::Launch {
                    provider: Provider::Codex,
                    recipe: LaunchRecipe {
                        program: program.to_string_lossy().into_owned(),
                        arguments: vec!["--remote".into(), "unix://".into()],
                        working_directory: root.clone(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(source.clone()),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            };
            assert!(codex.claim_owned_codex_listener(&root.join("run"), &source));
            let mut launch = codex.launch.clone();
            launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            let mut checkpoint = Checkpoint::new(
                source.clone(),
                Vec::new(),
                carries_terminal
                    .then(|| Carried {
                        source: shell_terminal(&root, &source),
                        previous_sources: Vec::new(),
                        relaunches: Vec::new(),
                        options: Default::default(),
                    })
                    .into_iter()
                    .collect(),
                vec![Chat {
                    source: codex,
                    previous_sources: Vec::new(),
                    launch,
                }],
            );
            checkpoint.phase = Phase::Ready;
            checkpoint.preserve_carried = true;
            checkpoint
        };
        let store = Store::discover().unwrap();
        let untouched = |host: &SharedHost, saved: &[u8]| {
            assert_eq!(fs::read(&store.path).unwrap(), saved);
            assert!(!started.exists(), "a conversation was restarted");
            let state = host.lock().unwrap();
            assert!(state.chats.is_empty() && state.terminals.is_empty());
            assert_eq!(state.startup_recovery(), None);
        };

        let lost = checkpoint("earlier-boot", true);
        store.save(&lost).unwrap();
        let saved = fs::read(&store.path).unwrap();
        for attempt in ["first", "second"] {
            let host = start(attempt);
            assert!(matches!(
                set_aside_ended_by_reboot(&host, None),
                Err(HostError::UpdateFromAnotherBoot)
            ));
            untouched(&host, &saved);
        }

        // Within its own boot, restore decides.
        store.save(&checkpoint("this-boot", true)).unwrap();
        let saved = fs::read(&store.path).unwrap();
        let host = start("same-boot");
        assert!(!set_aside_ended_by_reboot(&host, None).unwrap());
        untouched(&host, &saved);

        // Restore already refuses one a start left partway.
        let mut partway = checkpoint("earlier-boot", true);
        partway.phase = Phase::Restoring;
        store.save(&partway).unwrap();
        let saved = fs::read(&store.path).unwrap();
        let host = start("partway");
        assert!(!set_aside_ended_by_reboot(&host, None).unwrap());
        assert!(!restore_settled(&host).unwrap());
        assert!(restore_ordinary_with_process_fixture(&host, &root).is_err());
        untouched(&host, &saved);

        // Without the terminal, the same checkpoint is replayed.
        store.save(&checkpoint("earlier-boot", false)).unwrap();
        let host = start("replayed");
        assert!(!set_aside_ended_by_reboot(&host, None).unwrap());
        restore_ordinary_with_process_fixture(&host, &root).unwrap();
        assert!(store.load().unwrap().is_none());
        assert_eq!(store.abandoned_checkpoints().unwrap().count(), 0);

        // So is each that restore can finish without the terminal's process.
        assert!(state::loses_carried_terminal(&lost));
        let mut restartable = lost.clone();
        restartable.preserve_carried = false;
        assert!(!state::loses_carried_terminal(&restartable));
        let mut setup = lost.clone();
        setup.carried[0]
            .source
            .launch
            .environment
            .insert("CAGENTS_WORKTREE_SETUP".into(), "1".into());
        assert!(!state::loses_carried_terminal(&setup));
        let mut console = lost.clone();
        let mut agent = lost.chats[0].clone();
        agent.source.id = lost.carried[0].source.id;
        agent.source.launch.provider = Provider::Claude;
        agent.source.owned_codex_listener = None;
        agent.source.native_continuity = NativeContinuity::RetainedClaudeActor {
            protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        console.chats.push(agent);
        assert!(!state::loses_carried_terminal(&console));
        console.carried.push(Carried {
            source: shell_terminal(&root, &console.proof),
            ..console.carried[0].clone()
        });
        assert!(
            state::loses_carried_terminal(&console),
            "another lost terminal still fails the replay"
        );
    }

    /// A finished update can leave its Prepared checkpoint behind, and cards
    /// move on after it. A later reboot has cost them nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_reboot_after_a_settled_update_changes_and_reports_nothing() {
        use crate::{
            model::CardKind,
            upgrade::handoff::{Carried, Checkpoint, Store},
        };
        use std::os::unix::fs::PermissionsExt;
        if !super::super::state::tests::upgrade_fixture_in_fresh_process() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let proof = |boot: &str, name: &str| HostSessionProof {
            host_session_id: HostSessionId::new(name),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(name),
        };
        let old = proof("earlier-boot", "source");
        let terminal = shell_terminal(&root, &old);
        let (recorded, newer) = (with_new_hint(&terminal), with_new_hint(&terminal));
        let store = Store::discover().unwrap();
        store
            .save(&Checkpoint::new(
                old.clone(),
                Vec::new(),
                vec![Carried {
                    source: recorded,
                    previous_sources: Vec::new(),
                    relaunches: Vec::new(),
                    options: Default::default(),
                }],
                Vec::new(),
            ))
            .unwrap();
        let checkpoint = fs::read(&store.path).unwrap();
        let checkpoint_hash = sha256_hex(&checkpoint);
        let (daemon, job, request) = install_fixture(&root);
        let reviewed = crate::update::impact::DaemonImpact {
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: old.clone(),
                token: "reviewed-before-prepare".into(),
                inventory_generation: 1,
                live_terminals: 1,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: 100,
            },
            policy: crate::update::impact::Policy::WhenIdle,
            sessions: Vec::new(),
            blockers: Vec::new(),
        };
        let settled = serde_json::json!({
            "version": 2,
            "job": job,
            "request_identity": sha256_hex(serde_json::to_vec(&reviewed).unwrap()),
            "job_request_hash": sha256_hex(&request),
            "reviewed": reviewed,
            "source": old,
            "checkpoint_hash": checkpoint_hash,
            "census": recovery::Census {
                terminals: vec![terminal.clone()],
                ..Default::default()
            },
            "adopted_terminals": [],
            "adopted_chats": [],
            "paused_terminals": [terminal.id],
            "paused_chats": [],
            "settled": true,
            "successor": proof("earlier-boot", "first-recovery"),
            "target": daemon,
            "target_hash": sha256_hex(fs::read(&daemon).unwrap()),
        });
        let outcome = store
            .path
            .with_file_name(format!("daemon-upgrade.recovery.{checkpoint_hash}.json"));
        fs::write(&outcome, serde_json::to_vec(&settled).unwrap()).unwrap();
        fs::set_permissions(&outcome, fs::Permissions::from_mode(0o600)).unwrap();

        let start = |database: &str| {
            let mut registry = super::super::model::Registry::at(&root.join(database)).unwrap();
            show_cards(
                &mut registry,
                &root,
                vec![CardKind::Terminal(newer.clone())],
            );
            let mut state = state::HostState::new(proof("this-boot", database));
            state.install_model(registry);
            Arc::new(state::HostLock::new(state))
        };
        let set_aside = |host: &SharedHost, computer: Option<&str>| {
            let claim = claim_after_reboot(&root, computer);
            set_aside_ended_by_reboot_with(host, Some(&claim), &daemon).unwrap()
        };

        // Restore settles it where the claim names no computer or another one.
        let unknown = start("unknown");
        assert!(!set_aside_ended_by_reboot_with(&unknown, None, &daemon).unwrap());
        assert!(restore_settled_from(&unknown, &store.path, &daemon).unwrap());
        let another = start("another");
        assert!(!set_aside(&another, Some("another computer")));
        assert!(restore_settled_from(&another, &store.path, &daemon).unwrap());
        assert_eq!(fs::read(&store.path).unwrap(), checkpoint);

        let here = start("here");
        assert!(!set_aside(&here, None));
        assert!(!store.path.exists());
        assert!(!restore_settled_from(&here, &store.path, &daemon).unwrap());
        assert_eq!(store.abandoned_checkpoints().unwrap().count(), 1);
        assert_eq!(here.lock().unwrap().update_ended_by_reboot, None);

        for host in [unknown, another, here] {
            super::super::save_abandoned_identities(&host);
            assert_eq!(cards(&host), [CardKind::Terminal(newer.clone())]);
            assert!(store.set_aside().sources.is_empty());
            assert!(store.unattached().unwrap().is_empty());
        }
    }

    /// The first update from a version that records no computer can end here:
    /// starts replay it and fail, until a person abandons it. Each conversation
    /// that only its checkpoint identifies must come back or be named.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_update_abandoned_after_refused_starts_returns_or_names_every_conversation() {
        use crate::{
            agent::Provider,
            agent_execution::HostedSession,
            model::CardKind,
            upgrade::handoff::{Carried, Chat, Checkpoint, Phase, Store, restored_chat},
        };
        use std::os::unix::fs::PermissionsExt;
        if !super::super::state::tests::upgrade_fixture_in_fresh_process() {
            return;
        }
        super::super::upgrade_inspect::wait_out_starting_processes_for_test();
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let proof = |boot: &str, name: &str| HostSessionProof {
            host_session_id: HostSessionId::new(name),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(name),
        };
        let old = proof("earlier-boot", "source");
        let database = root.join("model.sqlite3");
        for name in ["home", "codex-home", "run", "provider"] {
            crate::secure_file::prepare_private_directory(&root.join(name)).unwrap();
        }
        let provider = root.join("provider/codex");
        fs::write(&provider, "#!/bin/sh\nexit 91\n").unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
        let environment = std::collections::BTreeMap::from(
            [("HOME", "home"), ("CODEX_HOME", "codex-home")]
                .map(|(name, home)| (name.to_owned(), root.join(home).display().to_string())),
        );
        let start = |name: &str| -> SharedHost {
            let mut state = state::HostState::new(proof("this-boot", name));
            state.install_model(super::super::model::Registry::at(&database).unwrap());
            let host = Arc::new(state::HostLock::new(state));
            host.set_codex_listeners(super::super::chat::CodexListenerRoots::at(root.join("run")));
            host
        };
        let seed = |name: &str, issued: &dyn Fn(&mut Session)| {
            let directory = root.join(name);
            crate::secure_file::prepare_private_directory(&directory).unwrap();
            let mut source = Session {
                id: TerminalId::new(),
                launch: chat::Launch {
                    provider: Provider::Codex,
                    recipe: LaunchRecipe {
                        program: provider.display().to_string(),
                        arguments: vec!["--remote".into(), "unix://".into()],
                        working_directory: directory.clone(),
                        environment: environment.clone(),
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(old.clone()),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            };
            assert!(source.claim_owned_codex_listener(&root.join("run"), &old));
            issued(&mut source);
            drop(seed_managed_pane(&database, &directory, &source));
            let mut launch = source.launch.clone();
            launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            Chat {
                source,
                previous_sources: Vec::new(),
                launch,
            }
        };
        let unpaired = seed("unpaired", &|_| {});
        let paired = seed("paired", &|source| {
            source.terminal = Some(Box::new(crate::model::TerminalSession {
                id: source.id,
                launch: source.launch.recipe.clone(),
                ..shell_terminal(&root, &old)
            }));
        });
        // As issued before a listener was recorded beside its recipe.
        let legacy = seed("legacy", &|source| source.owned_codex_listener = None);
        let moved = seed("moved", &|_| {});
        let terminal = shell_terminal(&root, &old);
        let (recorded, newer) = (with_new_hint(&terminal), with_new_hint(&terminal));
        let mut registry = super::super::model::Registry::at(&database).unwrap();
        show_cards(
            &mut registry,
            &root,
            vec![CardKind::Terminal(newer.clone())],
        );
        drop(registry);
        let mut checkpoint = Checkpoint::new(
            old.clone(),
            Vec::new(),
            vec![Carried {
                source: recorded,
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: Default::default(),
            }],
            vec![
                unpaired.clone(),
                paired.clone(),
                legacy.clone(),
                moved.clone(),
            ],
        );
        checkpoint.phase = Phase::Restoring;
        let store = Store::discover().unwrap();
        store.save(&checkpoint).unwrap();

        // Each start replays it for real. The provider's holder can't start in
        // this fixture's boot, after the chat has its new capability.
        for attempt in ["first-refused", "second-refused"] {
            let host = start(attempt);
            for chat in &checkpoint.chats {
                let refused = super::super::chat::restore_upgrade(&host, chat).unwrap_err();
                super::super::chat::stop_failed_upgrade_restore(&host, chat, false)
                    .unwrap_or_else(|error| panic!("{error} after: {refused}"));
                let mut started = restored_chat(&chat.source, &chat.launch).unwrap();
                let allocator = proof("this-boot", attempt);
                started.proof = Some(allocator.clone());
                if let Some(terminal) = started.terminal.as_mut() {
                    terminal.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
                        recipe: chat.launch.terminal_recipe().unwrap(),
                        last_exit: None,
                    };
                }
                if started.owned_codex_listener.is_none() {
                    started.owned_codex_listener = Some(chat::OwnedCodexListener {
                        socket: chat.source.recorded_codex_socket().unwrap(),
                        allocator,
                    });
                }
                let registry = super::super::agent_execution::registry(&host).unwrap();
                let issued = registry
                    .lock()
                    .unwrap()
                    .retained_agent_authority_source(chat.source.id)
                    .unwrap();
                assert_eq!(issued, Some(HostedSession::Chat(started)), "{refused}");
            }
        }
        // A person went on in one chat with another conversation.
        let mut since = moved.source.clone();
        since.proof = Some(proof("this-boot", "since"));
        since.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        super::super::model::Registry::at(&database)
            .unwrap()
            .fresh_agent_authority(&HostedSession::Chat(since))
            .unwrap();

        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        drop(crate::daemon::HostLease::acquire(&paths, &old).unwrap());
        let abandoned = crate::upgrade::abandon(crate::upgrade::RunningAgents::Ignore).unwrap();
        assert_eq!(abandoned.checkpoint_only.unwrap().len(), 4);
        assert_eq!(store.set_aside().sources, std::slice::from_ref(&old));
        assert_eq!(store.set_aside().abandoned, [old]);

        let mut kept = [&unpaired, &paired, &legacy]
            .map(|chat| restored_chat(&chat.source, &chat.launch).unwrap())
            .to_vec();
        kept.push(moved.source.clone());
        for name in ["first", "second"] {
            let host = start(name);
            super::super::save_abandoned_identities(&host);
            let shown = cards(&host);
            assert_eq!(shown.len(), kept.len() + 1);
            for card in kept
                .iter()
                .cloned()
                .map(CardKind::Chat)
                // Someone may have worked on in it since.
                .chain([CardKind::Terminal(newer.clone())])
            {
                assert!(shown.contains(&card), "{card:?} in {shown:?}");
            }
            let registry = super::super::agent_execution::registry(&host).unwrap();
            for chat in &kept {
                let agent = registry.lock().unwrap().agent_for_session(chat.id);
                assert_eq!(
                    agent.unwrap().unwrap().session,
                    Some(HostedSession::Chat(chat.clone()))
                );
            }
            let told = store.unattached().unwrap();
            assert_eq!(told.len(), 1);
            assert_eq!(told[0].id, moved.source.id);
            assert_eq!(told[0].conversation, moved.launch.session_id);
            assert!(
                told[0].reason.starts_with("The update was abandoned")
                    && told[0].reason.contains("Resume chat"),
                "{}",
                told[0].reason
            );
            assert!(store.set_aside().sources.is_empty());
        }
    }

    /// Several archives can name one pane, and any start can end before it has
    /// saved what the newest recorded. No order of these may leave the pane
    /// with an older conversation.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_newest_archive_names_a_pane_however_often_saving_it_is_interrupted() {
        use crate::{
            agent::Provider,
            chat::NativeContinuity,
            model::CardKind,
            upgrade::handoff::{Chat, Checkpoint, Store},
        };
        use std::os::unix::fs::PermissionsExt;
        if !super::super::state::tests::upgrade_fixture_in_fresh_process() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let proof = |boot: &str, name: &str| HostSessionProof {
            host_session_id: HostSessionId::new(name),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(name),
        };
        let old = proof("earlier-boot", "source");
        let shown = Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: root.clone(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(old.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: NativeContinuity::RetainedClaudeActor {
                protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            },
        };
        let database = root.join("model.sqlite3");
        let start = || {
            let mut state = state::HostState::new(proof("this-boot", "successor"));
            state.install_model(super::super::model::Registry::at(&database).unwrap());
            Arc::new(state::HostLock::new(state))
        };
        let mut registry = super::super::model::Registry::at(&database).unwrap();
        show_cards(&mut registry, &root, vec![CardKind::Chat(shown.clone())]);
        drop(registry);
        let store = Store::discover().unwrap();
        let conversation = || uuid::Uuid::new_v4().to_string();
        let save = |saved_at_ms, conversation: &str| {
            let mut launch = shown.launch.clone();
            launch.session_id = Some(conversation.to_owned());
            let mut checkpoint = Checkpoint::new(
                old.clone(),
                Vec::new(),
                Vec::new(),
                vec![Chat {
                    source: shown.clone(),
                    previous_sources: Vec::new(),
                    launch,
                }],
            );
            checkpoint.saved_at_ms = saved_at_ms;
            store.save(&checkpoint).unwrap();
        };
        let named = |host: &SharedHost| match cards(host).as_slice() {
            [CardKind::Chat(chat)] => chat.launch.session_id.clone(),
            other => panic!("{other:?}"),
        };

        // Two archives no reboot made: an earlier version's, and a later one.
        save(None, &conversation());
        store.archive().unwrap();
        save(Some(1), &conversation());
        store.archive().unwrap();
        let newest = conversation();
        save(Some(2), &newest);

        // This start ends between setting the checkpoint aside and saving.
        let claim = claim_after_reboot(&root, None);
        assert!(set_aside_ended_by_reboot(&start(), Some(&claim)).unwrap());
        assert_eq!(store.set_aside().sources, std::slice::from_ref(&old));

        // The next can't read the archives.
        let archives: Vec<_> = std::fs::read_dir(store.path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with("daemon-upgrade.abandoned.")
            })
            .collect();
        assert_eq!(archives.len(), 3);
        let set_mode = |mode| {
            for archive in &archives {
                std::fs::set_permissions(archive, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        set_mode(0o644);
        let host = start();
        super::super::save_abandoned_identities(&host);
        assert_eq!(named(&host), None);
        assert_eq!(store.set_aside().sources, std::slice::from_ref(&old));
        set_mode(0o600);

        // The one after that can't save, and says so.
        let database = rusqlite::Connection::open(&database).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE UPDATE ON metadata
                 BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
            )
            .unwrap();
        super::super::save_abandoned_identities(&host);
        assert_eq!(named(&host), None, "no older archive fills in");
        assert_eq!(store.set_aside().sources, [old]);
        let told = store.unattached().unwrap();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].conversation.as_ref(), Some(&newest));
        drop(host);

        database.execute_batch("DROP TRIGGER refuse;").unwrap();
        for _start in 0..2 {
            let host = start();
            super::super::save_abandoned_identities(&host);
            assert_eq!(named(&host).as_ref(), Some(&newest));
            assert!(store.set_aside().sources.is_empty());
            assert!(store.unattached().unwrap().is_empty());
        }
    }
}
