//! Records the shape of every operation asked for by name.
//!
//! A named request and its reply read the same in every protocol, so a client
//! and a daemon of different releases may use each name both know. The shape is
//! recorded once, in `tests/fixtures/wire-formats/operations/<name>.json`, and
//! doesn't change: an incompatible revision gets a name of its own. The framed
//! examples in `capabilities/` cover what tracing can't see, such as a payload
//! that is JSON inside a string.

use super::*;
use crate::terminal_ipc::{capabilities::Capability, named::*};

type Traced = Result<Shapes, String>;

macro_rules! operations {
    ($($operation:ty),* $(,)?) => {
        vec![$((
            <$operation as Operation>::CAPABILITY,
            Shapes::trace::<$operation, <$operation as Operation>::Reply> as fn() -> Traced,
        )),*]
    };
}

/// Every operation there is.
fn operations() -> Vec<(Capability, fn() -> Traced)> {
    operations![
        AccountCheck,
        AccountModels,
        AccountOwnSettings,
        AccountReport,
        AccountsHistory,
        AgentSchedule,
        AgentSettings,
        AgentSlots,
        AgentStandings,
        AgentsLost,
        ArtifactShow,
        AttachCheckedTerminal,
        AttendedSide,
        AutomationDiscardFound,
        AutomationJson,
        AutomationOpenPane,
        AutomationRunDetail,
        AutomationWithVisibility,
        CandidateItems,
        CandidateList,
        CandidateRevision,
        ChatAccountRoute,
        ChatAnswerPending,
        ChatAutomations,
        ChatBranchBefore,
        ChatChildren,
        ChatContinueOn,
        ChatFind,
        ChatLatest,
        ChatOpenHistory,
        ChatOwnWindow,
        ChatPendingRequests,
        ChatReopens,
        ChatRequestTimes,
        ChatRunningCommands,
        ChatSent,
        ChatSettle,
        ChatStop,
        ChatResumesAfterStop,
        ChatTaskStop,
        ChatUnfinished,
        ChatWaitingWork,
        CheckoutChannel,
        CommandJson,
        DaemonShutdownWaiting,
        DeviceAnswerers,
        DevicePrompts,
        EndCodexForChat,
        FindInTranscript,
        HostedChat,
        RestartHostedChat,
        InterruptAgent,
        LimitWaits,
        MergePullRequest,
        MobileSessions,
        MobileSessionsV2,
        ModelCatalog,
        PhoneWatching,
        PrepareTerminalTranscript,
        PresentNotices,
        PromptDevices,
        RecoverTerminal,
        RemoveAgentName,
        RenameProject,
        ReopenObservedProject,
        ResolveExistingChat,
        RoutingUsage,
        SearchFiles,
        SendAsking,
        SendOnce,
        SessionListing,
        SessionListingV2,
        ShowDeviceNotices,
        StartAgent,
        StartAttached,
        StartUpdate,
        StewardQueue,
        TerminalHookActivity,
        TerminalsRunning,
        UpdateInterruptionImpact,
        UpdateStatus,
        UsageReport,
        WatchFiles,
        WorkFetch,
        WorkHolders,
        WorkSentBack,
        WorkShow,
        WorkspaceSequence,
        WorktreeCreation,
        crate::chat::draft_commands::Request,
        crate::device_service::daemon_settings::Request,
        crate::device_service::editor::Request,
        crate::device_service::file_replace::Request,
        crate::device_service::file_upload::TerminalFilePart,
        crate::device_service::project_trust::Request,
        crate::device_service::project_trust::v1::Request,
        crate::device_service::stored_image::Request,
        crate::device_service::worktree_cleanup::Request,
        crate::device_service::worktree_removal::Request,
        crate::device_trust::Relay,
        crate::device_trust::RelayStatuses,
        crate::device_trust::Sessions,
        crate::device_trust::SessionsV2,
        crate::mobile::access::Request,
        crate::terminal::typing::Typing,
        crate::work::PlanClearing,
        crate::work::RemovalBlocker,
        crate::work::Restore,
        crate::workspace_model::arrange::Arrangement,
        crate::worktree_deletion::Request,
    ]
}

/// Names that say how a side reads or does something, without a request of
/// their own.
const NOT_OPERATIONS: &[Capability] = &[
    Capability::WorkspaceSequence,
    Capability::DeviceRepositorySaveParts,
    Capability::DeviceIdentity,
    Capability::PersonStanding,
    Capability::WorktreeDisconnected,
    Capability::WorktreeDiscards,
    Capability::ChatClaudeSettings,
    Capability::LinkedPrompts,
    Capability::DaemonLeaving,
    Capability::BotAutomations,
    Capability::BotTriggers,
    Capability::BotImages,
];

fn recording(capability: Capability) -> PathBuf {
    fixture(PROTOCOL_VERSION)
        .with_file_name("operations")
        .join(format!("{}.json", capability.name()))
}

#[test]
fn every_name_is_a_recorded_operation_or_none() {
    let mut names = operations()
        .iter()
        .map(|(capability, _)| capability.name())
        .chain(NOT_OPERATIONS.iter().map(|capability| capability.name()))
        .collect::<Vec<_>>();
    let mut all = Capability::ALL
        .iter()
        .map(|capability| capability.name())
        .collect::<Vec<_>>();
    names.sort_unstable();
    all.sort_unstable();
    assert_eq!(names, all, "list each new operation in `operations`");
}

#[test]
fn every_operation_keeps_the_shape_it_was_recorded_with() {
    let record = std::env::var_os(RECORD).is_some();
    let mut problems = Vec::new();
    for (capability, trace) in operations() {
        let name = capability.name();
        let traced = match trace() {
            Ok(traced) => traced,
            Err(error) => {
                problems.push(format!("{name} can't be traced: {error}"));
                continue;
            }
        };
        let path = recording(capability);
        let recorded = std::fs::read_to_string(&path).ok();
        if record || recorded.is_none() {
            // Printed as well, for a runner that doesn't bring files back.
            let text = serde_json::to_string(&traced).unwrap();
            println!("{RECORD} {name} {text}");
        }
        if record {
            let text = serde_json::to_string_pretty(&traced).unwrap() + "\n";
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            continue;
        }
        let Some(recorded) = recorded else {
            problems.push(format!("{name} isn't recorded; record it with {RECORD}=1"));
            continue;
        };
        let recorded: Shapes = serde_json::from_str(&recorded)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        // Compares shapes; what a type is called here never reaches the wire.
        // Appended `Provider` variants in `WITHHELD_VARIANTS` are withheld by
        // `NamedEnvelope::new` for peers whose protocol predates them, so
        // operations recorded before a new provider keep their exact wire shape
        // for older peers while carrying the new provider for current peers.
        let withheld_providers: Vec<(&'static str, &'static str)> = WITHHELD_VARIANTS
            .iter()
            .filter(|(container, _, _)| *container == "cagents::agent::Provider")
            .map(|(container, variant, _)| (*container, *variant))
            .collect();
        let changed =
            decoding_lifecycle_differences(&recorded, &traced, &withheld_providers, &[], &[]);
        if changed.is_empty() {
            continue;
        }
        problems.push(format!(
            "{name} no longer has the shape it was recorded with. Sides of different releases \
             use it with each other: keep the shape (see `Recorded` in named.rs) or give the new \
             one a name of its own. Only if no release has this name, record it again with \
             {RECORD}=1:\n{}",
            changed.join("\n")
        ));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n\n"));
}
