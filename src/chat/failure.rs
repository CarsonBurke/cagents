//! Conservative, value-only presentation of provider failures. The original
//! diagnostic remains borrowed and unchanged; this never changes stored history,
//! provider state, retry policy, or account authority.
use std::{borrow::Cow, time::Duration};

use crate::agent::Provider;

fn provider_marker(provider: Provider) -> (&'static str, &'static str) {
    match provider {
        Provider::Claude => ("provider-error:claude", "Claude"),
        Provider::Codex => ("provider-error:codex", "Codex"),
        Provider::Omp => ("provider-error:omp", "Oh My Pi"),
        Provider::Antigravity => ("provider-error:antigravity", "Antigravity"),
        Provider::Muse => ("provider-error:muse", "Muse"),
        Provider::OpenCode => ("provider-error:opencode", "OpenCode"),
        Provider::Vibe => ("provider-error:vibe", "Mistral Vibe"),
    }
}

/// Adapter-only provenance, using the existing delivery representation. Call
/// only when the provider explicitly marked this exact text as a failure.
/// A child/user quotation being rendered as System text is not enough.
pub fn mark_provider_error(provider: Provider, item: &mut super::Item) -> bool {
    let super::ItemContent::Text { text, .. } = &mut item.content else {
        return false;
    };
    let body = std::mem::take(text);
    let (from, sender) = provider_marker(provider);
    item.role = super::Role::System;
    item.content = super::ItemContent::Delivery {
        kind: super::DeliveryKind::Notice,
        from: from.into(),
        sender: sender.into(),
        summary: "Provider request failed".into(),
        body,
    };
    true
}

/// Ends a child provider failure whose resident body is a bounded preview;
/// only its retained copy source holds the complete original.
/// Written before retention is decided, so it states only that the text is
/// partial; the failure card says whether the full original can be copied.
pub const PREVIEW_OMITTED: &str = "\n[Diagnostic preview shortened]";

/// Whether a provider failure's resident text is only a preview of it.
pub fn is_preview(text: &str) -> bool {
    text.ends_with(PREVIEW_OMITTED)
}

/// Require the full tuple and paired provider. Existing task/peer deliveries
/// can carry arbitrary names, so a matching `from` field alone is insufficient.
pub fn provider_error_text(provider: Provider, item: &super::Item) -> Option<&str> {
    let (expected_from, expected_sender) = provider_marker(provider);
    match &item.content {
        super::ItemContent::Delivery {
            kind: super::DeliveryKind::Notice,
            from,
            sender,
            summary,
            body,
        } if item.role == super::Role::System
            && from == expected_from
            && sender == expected_sender
            && summary == "Provider request failed" =>
        {
            Some(body)
        }
        _ => None,
    }
}

/// Claude text block IDs are generated as `<message-id>:<block-index>`.
/// Group only explicitly marked blocks from that proven carrier; other provider
/// ID formats and unmarked quotations have no inferred carrier identity.
pub fn provider_error_carrier(provider: Provider, item: &super::Item) -> Option<&str> {
    if provider != Provider::Claude {
        return None;
    }
    provider_error_text(provider, item)?;
    let (carrier, index) = item.id.rsplit_once(':')?;
    (!carrier.is_empty() && !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(carrier)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureKind {
    AccountLimit,
    Authentication,
    /// The provider refused the turn because the login has no usage
    /// allowance at all, such as a Muse login without a subscription.
    NoAllowance,
    Capacity,
    Connection,
    Interrupted,
    /// The provider's service turned the request itself down, often without
    /// saying why.
    Blocked,
    /// The system stopped the provider because memory ran out.
    OutOfMemory,
    /// The system stopped one of the provider's commands because memory ran
    /// out; the provider kept running.
    CommandOutOfMemory,
    /// The provider process ended without being asked to.
    Exited,
    /// The process that keeps the conversation didn't answer a request in
    /// time, or its answer broke off. It is still running.
    Unresponsive,
    /// The provider's CLI executable wasn't found.
    NotInstalled,
}

/// Opens the runtime's report of a provider that memory exhaustion ended.
/// The runtime composes these; they are not provider text.
pub const PROVIDER_OUT_OF_MEMORY: &str =
    "The computer ran out of memory, so the agent was stopped.";
/// Opens the runtime's report of a command that memory exhaustion ended
/// while its provider kept running.
pub const COMMAND_OUT_OF_MEMORY: &str =
    "The computer ran out of memory, so one of the agent's commands was stopped.";
/// How earlier builds opened the same reports. An agent kept running across
/// an update may still report with them.
const LEGACY_PROVIDER_OUT_OF_MEMORY: &str =
    "The system ran out of memory, so the agent was stopped.";
const LEGACY_COMMAND_OUT_OF_MEMORY: &str =
    "The system ran out of memory, so a command the agent started was stopped.";

/// Whether `report` is the runtime's report of a command memory exhaustion
/// ended, in this build's words or an earlier one's.
fn reports_command_out_of_memory(report: &str) -> bool {
    report.starts_with(COMMAND_OUT_OF_MEMORY) || report.starts_with(LEGACY_COMMAND_OUT_OF_MEMORY)
}

/// Who a notice the runtime writes into the transcript itself is from, in
/// place of a provider's or a teammate's name.
const RUNTIME_NOTICE_FROM: &str = "runtime-notice:cagents";
/// What a client that doesn't recognize [`command_stop_notice`] heads it
/// with: the same words the recognized notice reads as.
const COMMAND_STOP_SUMMARY: &str = "A command failed because the computer ran out of memory";

/// The runtime's record, at its place in the transcript, of commands that
/// memory exhaustion stopped while the agent carried on: `report` is what
/// [`Failure::parse`] reads as [`FailureKind::CommandOutOfMemory`]. It is a
/// moment of the conversation, not its state, so it never becomes the
/// conversation's error.
pub fn command_stop_notice(id: String, report: String, at: Option<u64>) -> super::Item {
    debug_assert!(reports_command_out_of_memory(&report));
    super::Item {
        id,
        role: super::Role::System,
        content: super::ItemContent::Delivery {
            kind: super::DeliveryKind::Notice,
            from: RUNTIME_NOTICE_FROM.into(),
            sender: String::new(),
            summary: COMMAND_STOP_SUMMARY.into(),
            body: report,
        },
        started_at: at,
        at,
    }
}

/// The report a [`command_stop_notice`] carries. Requires the whole tuple, as
/// [`provider_error_text`] does: a delivery from a teammate can carry any
/// name.
pub fn command_stop_text(item: &super::Item) -> Option<&str> {
    match &item.content {
        super::ItemContent::Delivery {
            kind: super::DeliveryKind::Notice,
            from,
            sender,
            summary,
            body,
        } if item.role == super::Role::System
            && from == RUNTIME_NOTICE_FROM
            && sender.is_empty()
            && summary == COMMAND_STOP_SUMMARY
            && reports_command_out_of_memory(body) =>
        {
            Some(body)
        }
        _ => None,
    }
}
/// Opens the runtime's report of a provider process that exited on its own.
pub const PROVIDER_EXITED: &str = "Provider exited with ";
/// Leads, in such a report, the end of what the provider printed as errors.
pub const PRINTED_ERRORS: &str = "\nProvider stderr (last 16 KiB): ";
/// Opens the runtime's report of a connection it lost to a provider still
/// running. What it failed with follows on lines of its own.
pub const CONNECTION_LOST: &str = "The connection to this chat's agent was lost, and it may still be working. Check what it did before you continue.";

/// The exact Oh My Pi request was refused before it accepted the prompt.
pub const OMP_PROMPT_REFUSED: &str = "Oh My Pi refused the prompt.";

/// What an ACP conversation reports of a setting its agent didn't take. The
/// sentences are the same for a model, a reasoning level and a mode, which
/// `what` names.
pub mod setting {
    pub(super) const NOT_CHANGED: &str = "did not change its";
    pub(super) const NOT_CONFIRMED: &str = "did not confirm";
    pub(super) const NOT_OFFERED: &str = "does not offer the";
    /// What [`not_changed`] and [`not_offered`] call a permission mode.
    pub const MODE: &str = "mode";
    /// What [`not_confirmed`] calls one.
    pub const PERMISSION_MODE: &str = "permission mode";

    /// The agent refused the change, saying `why`.
    pub fn not_changed(agent: &str, what: &str, value: &str, why: &str) -> String {
        format!("{agent} {NOT_CHANGED} {what} to {value:?}: {why}")
    }

    /// The agent answered without the new value.
    pub fn not_confirmed(agent: &str, what: &str, value: &str) -> String {
        format!("{agent} {NOT_CONFIRMED} {what} {value:?}.")
    }

    /// The agent lists no such value.
    pub fn not_offered(agent: &str, what: &str, value: &str) -> String {
        format!("{agent} {NOT_OFFERED} {what} {value:?} in this conversation.")
    }
}

/// What a chat reports of its permissions. cagents words it all, around what
/// the provider said, so the window can tell it from a failure of a turn. That
/// holds in a window that didn't ask for the change, and for a daemon older
/// than the window, so an opening once used stays recognized.
///
/// Codex's own refusal of a mode is not among them: it opens as its refusal
/// of any request does, and only the window that asked knows it.
pub mod permission {
    use super::{provider_marker, setting};
    use crate::agent::Provider;
    use std::fmt::Display;

    const CHANGE_FAILED: &str = "Claude couldn't change its permission settings";
    const READ_FAILED: &str = "Claude couldn't report its permission settings";
    const CHANGE_UNCONFIRMED: &str = "Claude didn't confirm the permission settings change";
    const CHANGE_UNREAD: &str =
        "Claude took the permission settings change but couldn't confirm it";
    const NOT_APPLIED: &str = "Claude did not apply the";
    const NOT_REMOVED: &str = "Claude did not remove the";
    const MODE_REFUSED: &str = "Claude set_permission_mode";
    const MODE_NOT_ENTERED: &str = "Claude can't switch to";
    const MODE_NOT_SAVED: &str = "Antigravity could not save its current permission mode";
    const MODE_UNSAFE: &str =
        "Antigravity stopped because its saved permission mode could not be updated safely";
    const MODE_UNPROTECTED: &str = "Could not protect Antigravity's saved permission mode";
    const MODE_NOT_PRESERVED: &str = "Cannot preserve Antigravity's chosen permission mode";
    const ACCOUNT_SETTINGS_UNREAD: &str = "Antigravity's account settings could not be read safely";
    /// As [`mode_not_preserved`], with no account directory to start it from.
    pub const NO_ACCOUNT_DIRECTORY: &str =
        "Antigravity needs an absolute account directory to keep the chosen permission mode.";
    /// An Antigravity conversation that came without the rules it had.
    pub const RULES_MISSING: &str =
        "Antigravity's chosen permission rules are missing. The conversation was not started.";
    const MODE_NOT_CHANGED: &str = "The permission mode wasn't changed.";
    const OPENINGS: [&str; 16] = [
        CHANGE_FAILED,
        READ_FAILED,
        CHANGE_UNCONFIRMED,
        CHANGE_UNREAD,
        NOT_APPLIED,
        NOT_REMOVED,
        MODE_REFUSED,
        MODE_NOT_ENTERED,
        MODE_NOT_SAVED,
        MODE_UNSAFE,
        MODE_UNPROTECTED,
        MODE_NOT_PRESERVED,
        ACCOUNT_SETTINGS_UNREAD,
        NO_ACCOUNT_DIRECTORY,
        RULES_MISSING,
        MODE_NOT_CHANGED,
    ];

    /// Claude refused a change to its settings, or one was no longer possible.
    pub fn change_failed(why: impl Display) -> String {
        format!("{CHANGE_FAILED}: {why}")
    }

    /// Claude didn't say what its settings are.
    pub fn read_failed(why: impl Display) -> String {
        format!("{READ_FAILED}: {why}")
    }

    /// Claude never answered a change to its settings.
    pub fn change_unconfirmed() -> String {
        format!("{CHANGE_UNCONFIRMED}; the panel shows the settings it reports now")
    }

    /// Claude took a change to its settings, and the read that was to confirm
    /// it failed.
    pub fn change_unread(why: impl Display) -> String {
        format!("{CHANGE_UNREAD}: {why}")
    }

    /// Claude took a new `entry` and then didn't list it.
    pub fn not_applied(entry: &str) -> String {
        format!(
            "{NOT_APPLIED} {entry}. Check the entry's syntax and Claude's policy, then try again. The panel shows Claude's actual settings."
        )
    }

    /// Claude took the removal of `entry` and then still listed it.
    pub fn not_removed(entry: &str) -> String {
        format!(
            "{NOT_REMOVED} {entry}; it may be set by a settings file the conversation cannot change. The panel shows Claude's actual settings."
        )
    }

    /// Claude refused a mode.
    pub fn mode_refused(why: impl Display) -> String {
        format!("{MODE_REFUSED}: {why}")
    }

    /// Claude Code can't be started in `mode`, which it takes only at launch.
    pub fn mode_not_entered(mode: &str, why: impl Display) -> String {
        format!("{MODE_NOT_ENTERED} {mode}: {why}")
    }

    /// The mode an Antigravity conversation is in wasn't saved for reopening it.
    pub fn mode_not_saved(why: impl Display) -> String {
        format!("{MODE_NOT_SAVED}: {why}. The conversation will reopen in a safer mode.")
    }

    /// As [`mode_not_saved`], where a broader mode may still be saved.
    pub fn mode_unsafe(why: impl Display) -> String {
        format!(
            "{MODE_UNSAFE}: {why}. Repair access to cagents' local data before reopening the conversation."
        )
    }

    /// The saved mode could not be narrowed ahead of a change, so the change
    /// was not made.
    pub fn mode_unprotected(why: impl Display) -> String {
        format!("{MODE_UNPROTECTED}: {why}. The mode change was not made.")
    }

    /// Antigravity's process could not be given its mode to start in.
    pub fn mode_not_preserved(why: impl Display) -> String {
        format!("{MODE_NOT_PRESERVED}: {why}. The conversation was not started.")
    }

    /// As [`mode_not_preserved`], for the account's own rules.
    pub fn account_settings_unread(why: impl Display) -> String {
        format!("{ACCOUNT_SETTINGS_UNREAD}: {why}. The conversation was not started.")
    }

    /// The conversation stays in the mode it was in, and `why`.
    pub fn mode_not_changed(why: &str) -> String {
        format!("{MODE_NOT_CHANGED} {why}")
    }

    /// `message` after `opening`, where that ends with a whole word of it:
    /// "its mode" does not open "its model".
    fn after<'a>(message: &'a str, opening: &str) -> Option<&'a str> {
        message
            .strip_prefix(opening)
            .filter(|rest| !rest.starts_with(char::is_alphanumeric))
    }

    /// Whether `message` reports that permissions could not be changed, read
    /// or saved, rather than a failure of a turn or of the conversation.
    pub fn is_reported(message: &str) -> bool {
        OPENINGS
            .iter()
            .any(|opening| after(message, opening).is_some())
            || Provider::ALL
                .into_iter()
                .filter(|provider| provider.speaks_acp())
                .filter_map(|provider| after(message, provider_marker(provider).1))
                .any(|report| {
                    [
                        (setting::NOT_CHANGED, setting::MODE),
                        (setting::NOT_OFFERED, setting::MODE),
                        (setting::NOT_CONFIRMED, setting::PERMISSION_MODE),
                    ]
                    .into_iter()
                    .any(|(fault, what)| {
                        report
                            .strip_prefix(' ')
                            .and_then(|report| after(report, fault))
                            .and_then(|report| report.strip_prefix(' '))
                            .and_then(|report| after(report, what))
                            .is_some()
                    })
                })
    }
}

/// A Stop made Oh My Pi drop the exact message before reading it.
pub const OMP_PROMPT_STOPPED: &str = "The turn was stopped before Oh My Pi got this message.";

/// Whether `reason` says Oh My Pi certainly doesn't have the message, so it
/// goes back to whoever wrote it.
pub fn omp_prompt_returned(reason: &str) -> bool {
    reason.starts_with(OMP_PROMPT_REFUSED) || reason == OMP_PROMPT_STOPPED
}

/// The daemon's answer about a chat that it no longer holds, as once a bot's
/// run ended. A connection attached to that chat gets nothing else.
pub const NOT_HOSTED: &str = "Exact native chat is not hosted; explicit recovery is required";

/// The daemon still has this chat ID, but this connection has no subscription.
pub const NOT_ATTACHED: &str = "Client is not attached to this chat";

/// Daemon refusals for cache reads when the requester's chat view changes.
pub mod cache_read {
    pub const HIDDEN: &str = "Make the chat visible before reading its cached content";
    pub const ATTACHMENT_CHANGED: &str = "Chat attachment changed while reading its cached content";

    pub fn interrupted(message: &str) -> bool {
        matches!(message, HIDDEN | ATTACHMENT_CHANGED)
    }
}

/// How the retained actor's socket transport reports a request it could not
/// complete. Each opens its message, and the request's name may follow, as in
/// "… during the `state` request". The runtime composes these; provider text
/// never starts with them.
pub mod actor_transport {
    /// The request's deadline passed before its answer arrived.
    pub const DEADLINE: &str = "Retained actor socket deadline expired";
    /// The deadline had passed before an inspection could be sent.
    pub const INSPECT_DEADLINE: &str =
        "Retained actor deadline expired before the `inspect` request";
    /// The connection's descriptor was closed while waiting on it.
    pub const DESCRIPTOR_CLOSED: &str = "Retained actor socket descriptor closed";
    /// The actor stopped reading a request partway through.
    pub const STOPPED_ACCEPTING: &str = "Retained actor socket stopped accepting data";
    /// The actor closed the connection before its whole answer arrived.
    pub const ENDED_EARLY: &str = "Retained actor response ended early";

    /// Whether `report` is one of these, and if so, whether the actor ran
    /// out of time rather than breaking the connection off.
    pub fn timed_out(report: &str) -> Option<bool> {
        let opens = |known: &str| report.starts_with(known);
        if opens(DEADLINE) || opens(INSPECT_DEADLINE) {
            Some(true)
        } else if opens(DESCRIPTOR_CLOSED) || opens(STOPPED_ACCEPTING) || opens(ENDED_EARLY) {
            Some(false)
        } else {
            None
        }
    }
}

/// Whether a reported error tells of something the agent carried on past,
/// or of one send the conversation outlived, rather than a failure of the
/// conversation. It still gets its notice in the transcript, but the
/// conversation's state does not become an error.
pub fn is_notice(message: &str) -> bool {
    without_mode_notice(message).is_none_or(|message| {
        reports_command_out_of_memory(message.trim_start())
            || answers_one_send(message)
            || says_mode_set(message)
    })
}

/// How a report begins that the chat has the permission mode chosen, though
/// not all that goes with it.
pub const MODE_SET: &str = "The permission mode is set, but";

/// Whether `message` is a [`MODE_SET`] report, which is why nothing failed.
pub fn says_mode_set(message: &str) -> bool {
    message.starts_with(MODE_SET)
}

/// How the daemon's word that a chat has yet to get its permission mode ends.
/// It is the last line of the chat's error, under what the provider reported,
/// and goes once the mode is there.
pub const MODE_UNTAKEN: &str = "Nothing new starts until it is. Choose a permission mode to go on.";

/// The two parts of [`mode_unconfirmed`] around the first mode it names.
const MODE_UNCONFIRMED: &str = " didn't confirm ";
const MODE_KEPT: &str = ", so this chat still has ";

/// The daemon's word that a chat goes on in the mode `in_force`, since its
/// provider refused `asked`, or didn't answer. It stands where the
/// [`MODE_UNTAKEN`] line does, until the chat has another mode or process.
pub fn mode_unconfirmed(provider: Provider, asked: &str, in_force: &str) -> String {
    let asked = super::permission_mode::label(provider, asked);
    let in_force = super::permission_mode::label(provider, in_force);
    let provider = provider.label();
    format!(
        "{provider}{MODE_UNCONFIRMED}{asked}{MODE_KEPT}{in_force}. To clear this, choose any permission mode."
    )
}

/// The two parts of [`mode_used_last`] that name no mode.
const MODE_USED_LAST: &str = "This chat was last used with ";
const MODE_GO_BACK: &str = ", so it has that now. To go back to ";

/// The daemon's word that a chat has the mode `in_force`, which allows less than
/// `before`, since it was given that outside cagents. `None` where no mode
/// stands for what it may do. It stands where the [`MODE_UNTAKEN`] line does,
/// until the person chooses a mode.
pub fn mode_used_last(provider: Provider, in_force: Option<&str>, before: &str) -> String {
    let in_force = in_force.map_or_else(
        || super::permission_mode::own(provider),
        |mode| super::permission_mode::label(provider, mode).to_owned(),
    );
    let before = super::permission_mode::label(provider, before);
    format!("{MODE_USED_LAST}{in_force}{MODE_GO_BACK}{before}, choose it.")
}

/// The daemon's word that a fork couldn't get what the chat it was made from may
/// do, for which no mode stands. It stands where the [`MODE_UNTAKEN`] line does,
/// until the person chooses a mode.
pub const FORK_WITH_LESS: &str = "This fork couldn't get the permissions of the chat it was made from, so it has Read only. To allow more, choose a permission mode.";

/// The error in `message` that the provider reported, without the daemon's
/// [`MODE_UNTAKEN`], [`mode_unconfirmed`], [`mode_used_last`] or
/// [`FORK_WITH_LESS`] line, which says nothing of a turn or a message sent.
pub fn without_mode_notice(message: &str) -> Option<&str> {
    let last = message.rsplit('\n').next().unwrap_or(message);
    let unconfirmed = last
        .split_once(MODE_UNCONFIRMED)
        .is_some_and(|(_, modes)| modes.contains(MODE_KEPT));
    let used_last = last.starts_with(MODE_USED_LAST) && last.contains(MODE_GO_BACK);
    let untaken = message.ends_with(MODE_UNTAKEN);
    if !untaken && !unconfirmed && !used_last && last != FORK_WITH_LESS {
        return Some(message);
    }
    message.rsplit_once('\n').map(|(reported, _)| reported)
}

/// Whether `message` answers one send and leaves the conversation as it
/// was: a [`DeliveryOutcome`] that does, an [`account_switch_refused`] or
/// [`account_move_refused`] report, or the daemon's word that it had no room to store the message
/// ([`DISK_FULL`](crate::terminal_ipc::DISK_FULL)). The next attempt, whether
/// the reader's or an automatic one, replaces it.
pub fn answers_one_send(message: &str) -> bool {
    DeliveryOutcome::parse(message).is_some_and(|outcome| outcome.notice)
        || account_switch_refusal_reason(message).is_some()
        || is_account_move_refused(message)
        || message.trim() == crate::terminal_ipc::DISK_FULL
}

/// What a send's notice says when its automatic account switch was refused
/// before anything changed for a reason of the daemon's own, such as another
/// owner of the conversation or a history the other account can't take. The
/// reason varies, so it follows in [`account_switch_refused`].
pub const ACCOUNT_SWITCH_REFUSED: &str = "Your message wasn't sent. This conversation's account can't be used right now, and cagents couldn't move the conversation to another account.";
/// The daemon's refusal of an account switch asked for from a state the
/// conversation has since moved on from. Nothing closed. What followed may be
/// only the end of a turn's own reporting, such as its final usage, so whoever
/// asked may look again and ask from what it finds.
pub const ACCOUNT_SWITCH_OUTDATED: &str = "The conversation changed just before it could move to another account, so it was left as it was.";

/// The report of a send whose automatic account switch was refused before
/// anything changed, for the refusal's own `reason`.
pub fn account_switch_refused(reason: &str) -> String {
    format!("{ACCOUNT_SWITCH_REFUSED}\n\n{reason}")
}

/// The refusal's own reason, when `message` is an [`account_switch_refused`]
/// report. Only a report that opens with the summary is one, never text that
/// quotes it.
pub fn account_switch_refusal_reason(message: &str) -> Option<&str> {
    message
        .trim_start()
        .strip_prefix(ACCOUNT_SWITCH_REFUSED)?
        .strip_prefix("\n\n")
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
}

/// How [`account_move_refused`] begins, before the account it names.
const ACCOUNT_MOVE_REFUSED: &str = "Your message wasn't sent. This chat couldn't move to ";

/// The report of a send that was to take its chat to `account`, which the
/// person picked for it, and was refused for `reason` before anything changed.
pub fn account_move_refused(account: &str, reason: &str) -> String {
    format!("{ACCOUNT_MOVE_REFUSED}{account}.\n\n{reason}")
}

fn is_account_move_refused(message: &str) -> bool {
    message
        .trim_start()
        .strip_prefix(ACCOUNT_MOVE_REFUSED)
        .and_then(|rest| rest.split_once(".\n\n"))
        .is_some_and(|(account, reason)| !account.is_empty() && !reason.trim().is_empty())
}

/// How [`provider_not_installed`] ends, after the program it names: looked
/// for on the launch's `PATH`, or at the path it is named by.
const NOT_ON_LAUNCH_PATH: &str = "was found on the PATH cagents starts agents with.";
const NOT_AT_PATH: &str = "exists.";

/// The provider that a launch of `program` runs: by its own executable, or by
/// the separate one its chats run, such as Mistral Vibe's `vibe-acp`.
fn launched_provider(program: &str) -> Option<Provider> {
    Provider::from_program(program).or_else(|| {
        let name = std::path::Path::new(program).file_name()?.to_str()?;
        Provider::from_acp_program(name)
    })
}

/// What a start reports when the daemon finds no executable `program` to
/// launch, in the provider's name where it is one of cagents' providers.
/// A window recognizes it with [`not_installed_provider`] to say where the
/// provider is missing and which one it can start instead.
pub fn provider_not_installed(program: &str) -> String {
    let name = launched_provider(program).map_or(program, |provider| provider.label());
    let looked = if program.contains('/') {
        NOT_AT_PATH
    } else {
        NOT_ON_LAUNCH_PATH
    };
    format!("{name} couldn't start: no executable `{program}` {looked}")
}

/// The provider a [`provider_not_installed`] report names, when `message`
/// is exactly one.
pub fn not_installed_provider(message: &str) -> Option<Provider> {
    let (name, rest) = message
        .trim()
        .split_once(" couldn't start: no executable `")?;
    let program = rest
        .strip_suffix(NOT_ON_LAUNCH_PATH)
        .or_else(|| rest.strip_suffix(NOT_AT_PATH))?
        .strip_suffix("` ")?;
    launched_provider(program).filter(|provider| provider.label() == name)
}

/// How the daemon prefixes an error from reopening an agent's conversation.
const CANNOT_REOPEN_CONVERSATION: &str = "Cannot reopen the agent's conversation: ";

/// Whether `message` reports that `provider`'s own executable could not be
/// started: it was not found on the launch path, or the OS refused to execute
/// it (missing, permission denied, bad interpreter, exec format error, etc.).
/// Recognizes the same reports when wrapped by conversation-reopen failures,
/// without matching ordinary tool or turn errors.
pub fn is_launch_failure(provider: Provider, message: &str) -> bool {
    let trimmed = message.trim();
    let inner = trimmed
        .strip_prefix(CANNOT_REOPEN_CONVERSATION)
        .map(str::trim_start)
        .unwrap_or(trimmed);
    if not_installed_provider(inner) == Some(provider) {
        return true;
    }
    let Some(rest) = inner.strip_prefix("Cannot start ") else {
        return false;
    };
    let Some((program, detail)) = rest.split_once(": ") else {
        return false;
    };
    if launched_provider(program.trim()) != Some(provider) {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    [
        "no such file or directory",
        "permission denied",
        "enoent",
        "eacces",
        "exec format error",
        "enoexec",
        "bad interpreter",
        "not a directory",
        "enotdir",
        "is a directory",
        "eisdir",
        "cannot execute",
        "not executable",
        "(os error 2)",
        "(os error 8)",
        "(os error 13)",
        "(os error 20)",
        "(os error 21)",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// How many of a provider's last lines can say why it ended. Errors before
/// them are ones it carried on after.
const LAST_LINES: usize = 8;

/// The last lines a runtime exit report holds of what the provider printed
/// as errors. None for one ended by a signal from outside, which nothing it
/// printed explains.
fn last_words(report: &str) -> Vec<String> {
    let Some((head, printed)) = report
        .strip_prefix(PROVIDER_EXITED)
        .and_then(|report| report.split_once(PRINTED_ERRORS))
    else {
        return Vec::new();
    };
    if [
        "(SIGKILL)",
        "(SIGTERM)",
        "(SIGINT)",
        "(SIGHUP)",
        "(SIGQUIT)",
    ]
    .iter()
    .any(|signal| head.lines().next().unwrap_or_default().contains(signal))
    {
        return Vec::new();
    }
    // Bounded work: a listing reads this each time it is drawn.
    let mut start = printed.len().saturating_sub(4096);
    while !printed.is_char_boundary(start) {
        start += 1;
    }
    last_said(crate::process::readable_lines(&printed.as_bytes()[start..]))
}

/// The last of `lines` that can say why a provider ended.
fn last_said(lines: impl Iterator<Item = String>) -> Vec<String> {
    let mut kept = Vec::new();
    let mut in_backtrace = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("stack backtrace:") {
            in_backtrace = true;
            continue;
        }
        if in_backtrace {
            if is_backtrace_continuation(trimmed) {
                continue;
            }
            in_backtrace = false;
        }
        if let Some(said) = said_line(trimmed) {
            kept.push(said.to_owned());
        }
    }
    kept.drain(..kept.len().saturating_sub(LAST_LINES));
    kept
}

/// Whether `line` (already trimmed) continues a Rust `stack backtrace:` block.
fn is_backtrace_continuation(line: &str) -> bool {
    !line.contains(char::is_alphanumeric)
        || line.starts_with("at ")
        || line.split_once(": ").is_some_and(|(frame, rest)| {
            !frame.is_empty() && frame.bytes().all(|byte| byte.is_ascii_digit()) && !rest.is_empty()
        })
}

/// Whether `line` (already trimmed) is only a runtime version banner.
fn is_runtime_version(line: &str) -> bool {
    line.starts_with("Node.js v")
        || line.starts_with("Bun v")
        || line
            .strip_prefix("Deno ")
            .map(|rest| rest.strip_prefix('v').unwrap_or(rest))
            .is_some_and(|version| {
                version.starts_with(|c: char| c.is_ascii_digit())
                    && version.contains('.')
                    && !version.contains(char::is_whitespace)
            })
}

/// Whether `line` (already trimmed) is a bare URL with no explanation.
fn is_standalone_url(line: &str) -> bool {
    (line.starts_with("https://") || line.starts_with("http://"))
        && !line.contains(char::is_whitespace)
}

/// Why a provider ended, by the `lines` it printed as errors: one bounded
/// line, or `None` when they give no reason.
pub fn printed_reason(lines: impl Iterator<Item = String>) -> Option<String> {
    stated_reason(&last_said(lines))
}

/// What a printed line says, without the time and level a log leads it with.
/// `None` for one that gives no reason: a log line below an error, a stack
/// frame, a hint about traces, a bare URL, the runtime's version, or a line
/// without words.
fn said_line(line: &str) -> Option<&str> {
    let line = line.trim();
    if !line.contains(char::is_alphanumeric)
        || line.starts_with("at ")
        || line.starts_with("note: ")
        || is_runtime_version(line)
        || is_standalone_url(line)
    {
        return None;
    }
    // `2026-01-02T03:04:05.678Z ERROR codex_core: it failed`
    let logged = line
        .split_once(char::is_whitespace)
        .filter(|(time, _)| time.starts_with(|c: char| c.is_ascii_digit()) && time.contains(':'))
        .map_or(line, |(_, logged)| logged.trim_start());
    match logged.split_once(char::is_whitespace) {
        Some(("ERROR", said)) => Some(said.trim_start()),
        Some(("WARN" | "INFO" | "DEBUG" | "TRACE", _)) => None,
        _ => Some(line),
    }
}

/// The one of `lines` that best says why the provider ended, in one bounded
/// line: the last that names an error, else the last.
fn stated_reason(lines: &[String]) -> Option<String> {
    const LIMIT: usize = 160;
    let named = lines.iter().rposition(|line| {
        let line = line.to_ascii_lowercase();
        ["error", "fatal", "panicked at", "panic(", "panic: "]
            .iter()
            .any(|word| line.contains(word))
    });
    let mut at = named.or(lines.len().checked_sub(1))?;
    // A Rust panic says where it happened on a line of its own first.
    if lines[at].contains("panicked at") && lines[at].ends_with(':') && at + 1 < lines.len() {
        at += 1;
    }
    let line = lines[at].trim_end_matches(['.', ':']);
    Some(match line.char_indices().nth(LIMIT) {
        Some((cut, _)) => format!("{}\u{2026}", line[..cut].trim_end()),
        None => line.to_owned(),
    })
}

/// Whether an agent's command line didn't know something it was started with:
/// what cagents passes, when the agent is too old, or an option of the
/// person's own.
fn refuses_an_argument(line: &str) -> bool {
    [
        "error: unknown option",
        "error: unexpected argument",
        "error: unrecognized subcommand",
    ]
    .iter()
    .any(|refusal| line.starts_with(refusal))
}

/// What a runtime exit report says happened to the provider, in words, with
/// the reason it gave last, if it gave one. The signal itself stays in the
/// details.
fn exit_summary(name: &str, message: &str, last_words: &[String]) -> String {
    let mut summary = exit_outcome(name, message);
    if let Some(reason) = stated_reason(last_words) {
        summary.push_str(": ");
        summary.push_str(&reason);
    }
    summary
}

fn exit_outcome(name: &str, message: &str) -> String {
    let status = message
        .find(PROVIDER_EXITED)
        .and_then(|at| message[at + PROVIDER_EXITED.len()..].lines().next())
        .map(str::trim)
        .unwrap_or_default();
    if let Some(code) = status.strip_prefix("exit status: ") {
        // A report can continue on the same line with the provider's output.
        let end = code
            .find(|c: char| !(c.is_ascii_digit() || c == '-'))
            .unwrap_or(code.len());
        if end > 0 {
            return format!("{name} quit unexpectedly with code {}", &code[..end]);
        }
    }
    // `9 (SIGKILL)`, possibly followed by `(core dumped)`.
    let signal = status
        .strip_prefix("signal: ")
        .and_then(|signal| signal.split_once('('))
        .and_then(|(_, name)| name.split_once(')'))
        .map(|(name, _)| name.trim());
    match signal {
        Some("SIGKILL") => format!("{name} was force-stopped"),
        Some("SIGTERM" | "SIGINT" | "SIGHUP" | "SIGQUIT") => format!("{name} was stopped"),
        Some(_) => format!("{name} crashed"),
        None => format!("{name} stopped unexpectedly"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure<'a> {
    pub kind: FailureKind,
    /// Group only within the same exact conversation/account. A known account
    /// limit with a reported reset has semantic identity; other incidents keep
    /// the exact original text so different failures cannot silently disappear.
    pub key: Cow<'a, str>,
    pub summary: String,
    /// Guidance, never an instruction to the provider or an automatic retry.
    pub action: &'static str,
    pub reset: Option<String>,
    /// The provider's own reason, where the summary stands in for words the
    /// reader needs to see as well: why a login has no allowance, why the
    /// service refused a request, or what a failure known only by its code is
    /// about.
    pub reason: Option<Cow<'a, str>>,
    pub details: &'a str,
}

fn bounded_prefix(text: &str) -> String {
    text.chars().take(8192).collect()
}

impl<'a> Failure<'a> {
    /// The summary without when the limit resets.
    pub fn without_reset(&self) -> &str {
        self.reset
            .as_deref()
            .and_then(|reset| self.summary.strip_suffix(reset))
            .and_then(|summary| summary.strip_suffix(" · resets "))
            .unwrap_or(&self.summary)
    }

    /// Call only for provider error/system/tool-failure surfaces, never arbitrary
    /// user or assistant prose. Unknown failures retain the caller's fallback.
    pub fn parse(provider: Provider, message: &'a str) -> Option<Self> {
        // Provider diagnostics can include many megabytes of request bodies.
        // Classifying a visible notice must have a bounded allocation/work cost.
        // An adapter's report is classified by what it repeats, as the item
        // carrying the same text is, so the two read as one failure. Its code
        // decides only what the text leaves open.
        let codex = (provider == Provider::Codex)
            .then(|| codex_error_parts(message))
            .flatten();
        let (reported_kind, text) = match (codex, claude_error_parts(message)) {
            (Some((code, body)), _) => (Some(code.kind()), body),
            (None, Some((code, body))) if !body.trim().is_empty() => (
                (code == "rate_limit").then_some(FailureKind::AccountLimit),
                body,
            ),
            _ => (None, message),
        };
        // The runtime's words carry on with what the connection failed with,
        // which is no failure of the reader's network.
        if text.starts_with(CONNECTION_LOST) {
            return None;
        }
        let last_words = last_words(text);
        let prefix: String = if text.starts_with(PROVIDER_EXITED) {
            // How it ended and what it said last, not what the connection to
            // it said meanwhile, nor errors it had carried on after.
            let mut said = bounded_prefix(text.lines().next().unwrap_or_default());
            for line in &last_words {
                said.push('\n');
                said.push_str(line);
            }
            said
        } else {
            bounded_prefix(text)
        };
        let (structured_kind, signal) = match classification_signal(&prefix) {
            Some(classified) => classified,
            None => (Some(reported_kind?), Cow::Borrowed("")),
        };
        let claude_login = (provider == Provider::Claude)
            .then(|| super::claude_login::ClaudeLogin::parse(message))
            .flatten();
        let lower = signal.to_ascii_lowercase();
        let contains = |needles: &[&str]| needles.iter().any(|s| lower.contains(s));
        // The runtime's own exit reports lead their message; provider text
        // never starts with them.
        let runtime_report = signal.trim_start();
        let reached = reached_limit(&signal);
        let quota = (provider == Provider::Antigravity)
            .then(|| antigravity_quota(&signal))
            .flatten();
        let limit = quota.unwrap_or_else(|| limit_name(reached));
        let timed_out = actor_transport::timed_out(runtime_report);
        let kind = if claude_login.is_some() {
            // Before the text's own error type, which can't say whose
            // credentials were refused.
            FailureKind::Authentication
        } else if let Some(kind) = structured_kind {
            kind
        } else if timed_out.is_some() {
            FailureKind::Unresponsive
        } else if runtime_report.starts_with(PROVIDER_OUT_OF_MEMORY)
            || runtime_report.starts_with(LEGACY_PROVIDER_OUT_OF_MEMORY)
        {
            FailureKind::OutOfMemory
        } else if reports_command_out_of_memory(runtime_report) {
            FailureKind::CommandOutOfMemory
        } else if not_installed_provider(runtime_report).is_some() {
            FailureKind::NotInstalled
        } else if super::no_allowance_reason(provider, runtime_report).is_some() {
            // Before limits: the provider's reason may mention its quota.
            FailureKind::NoAllowance
        } else if reached.is_some()
            || quota.is_some()
            || contains(&[
                "usage limit is reached",
                "usage limit reached",
                "session limit reached",
                "rate_limit_error",
                "claude: rate_limit",
                // A subagent's API failure as Claude Code reports it to its
                // parent: "… (error type rate_limit, HTTP 429, request id …)".
                "error type rate_limit",
                "usage_limit_reached",
                "insufficient_quota",
                "quota exceeded",
                "quota exhausted",
                "exceeded your current quota",
            ])
        {
            FailureKind::AccountLimit
        } else if super::requires_sign_in(provider, &signal)
            || contains(&[
                "authentication_error",
                "invalid_api_key",
                "invalid api key",
                "authentication failed",
                "please log in again",
                "please sign in again",
                "access token could not be refreshed",
                "refresh token has expired",
                "refresh token is expired",
                "refresh token has been revoked",
                "refresh token has already been used",
                "oauth token expired",
            ])
        {
            FailureKind::Authentication
        } else if contains(&[
            "overloaded_error",
            "provider is at capacity",
            // "Selected model is at capacity. Please try a different model."
            "model is at capacity",
            "server is overloaded",
            "temporarily overloaded",
        ]) {
            FailureKind::Capacity
        } else if contains(&[
            "connection reset by peer",
            "connection refused",
            "network is unreachable",
            "connection timed out",
            "websocket connection closed",
            // Claude Code's own words once it has stopped trying. Those that
            // go on with a colon are about certificates, which no later
            // attempt gets past, except for a network that wants a sign-in.
            "unable to connect to api. ",
            "unable to connect to api (",
            "unable to connect to api: sign in to network",
            "api error: connection error",
            "api error: request timed out",
            // Codex's.
            "error sending request for url",
            "stream closed before response.completed",
        ]) || lower
            .trim_end()
            .trim_end_matches('.')
            .ends_with("unable to connect to api")
        {
            FailureKind::Connection
        } else if contains(&[
            "request was interrupted",
            "request was cancelled",
            "request was canceled",
            "turn was interrupted",
        ]) {
            FailureKind::Interrupted
        } else if contains(BLOCKED_PATTERNS) {
            FailureKind::Blocked
        } else if runtime_report.starts_with(PROVIDER_EXITED) {
            // Last: the output it carries often names a more specific cause.
            FailureKind::Exited
        } else if let Some(kind) = reported_kind {
            // Only what the words leave open.
            kind
        } else {
            return None;
        };
        let name = match provider {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
            Provider::Omp => "Oh My Pi",
            Provider::Antigravity => "Antigravity",
            Provider::Muse => "Muse",
            Provider::OpenCode => "OpenCode",
            Provider::Vibe => "Mistral Vibe",
        };
        // What stopped is the provider's program, named as the stopped
        // chat's controls name it, rather than its service.
        let program = provider.label();
        let reset = (kind == FailureKind::AccountLimit)
            .then(|| reported_reset(&signal))
            .flatten();
        let retry = (kind == FailureKind::Capacity)
            .then(|| reported_retry(&signal))
            .flatten();
        let (mut summary, action) = match (kind, claude_login) {
            (FailureKind::Authentication, Some(login)) => {
                (login.summary().to_owned(), login.action())
            }
            (FailureKind::AccountLimit, _) => (
                format!("{name} {limit} limit reached"),
                limit_action(provider, limit),
            ),
            // Antigravity's sign-in is in the desktop keyring only where it
            // is too old to keep it where its agents can read it.
            (FailureKind::Authentication, _) if super::sign_in_needs_update(provider, &signal) => (
                "Antigravity needs an update to sign in".to_owned(),
                "Update Antigravity by running agy update, then sign in to it again from cagents.",
            ),
            (FailureKind::Authentication, _) if provider == Provider::Antigravity => (
                format!("{name} sign-in needs attention"),
                "Sign in to Antigravity again from cagents. Agents in cagents read this sign-in from a file, not the desktop keyring.",
            ),
            (FailureKind::Authentication, _) => (
                format!("{name} sign-in needs attention"),
                "Check the selected account and sign in again.",
            ),
            (FailureKind::NoAllowance, _) => (
                format!("{name} has no usage available on this login"),
                "Add a subscription to this login, or sign in with one that has it, then send your message again.",
            ),
            (FailureKind::Capacity, _) => (
                format!("{name} is temporarily at capacity"),
                // How long it lasts is said only when the provider does.
                "",
            ),
            (FailureKind::Connection, _) => (
                format!("{name} connection was interrupted"),
                "Check your internet connection, then try again.",
            ),
            (FailureKind::Interrupted, _) => (
                format!("{name} request was interrupted"),
                "Check what was done before you continue.",
            ),
            // Rewording isn't known to help: the same request has gone
            // through later. A service that gives its reason is quoted.
            (FailureKind::Blocked, _) => (format!("{name}'s service refused to answer"), ""),
            (FailureKind::OutOfMemory, _) => (
                format!("{program} stopped because the computer ran out of memory"),
                "Free up some memory, then send a message to go on.",
            ),
            (FailureKind::CommandOutOfMemory, _) => (
                // Its step reads "failed", as the agent reported it: this
                // says why, in the same word.
                COMMAND_STOP_SUMMARY.to_owned(),
                // Shown for as long as the notice is, so it must stay true
                // after the agent finishes.
                "The agent was told the command failed.",
            ),
            (FailureKind::Exited, _) => (
                exit_summary(program, &signal, &last_words),
                // A message starts it again, or the chat's controls offer what
                // fits, and the notice's details hold what it reported.
                if last_words.iter().any(|line| refuses_an_argument(line)) {
                    "It may be too old for cagents, or was given an option it doesn't know. Update it or remove the option, then try again."
                } else {
                    ""
                },
            ),
            (FailureKind::Unresponsive, _) => (
                if timed_out == Some(true) {
                    format!("{program} didn't respond in time")
                } else {
                    format!("{program} stopped responding partway through")
                },
                // The actor is still running: nothing was lost, and a read
                // it missed is asked for again until it answers.
                "This can happen while the computer is very busy. The conversation is kept, and this clears once it answers.",
            ),
            (FailureKind::NotInstalled, _) => (
                format!("{program} isn't installed"),
                "Install it, then try again.",
            ),
        };
        if let Some(reset) = &reset {
            summary.push_str(" · resets ");
            summary.push_str(reset);
        }
        if let Some(retry) = &retry {
            summary.push_str(" · try again ");
            summary.push_str(retry);
        }
        let key = match &reset {
            // Distinct limits that happen to reset together stay distinct.
            Some(reset) => Cow::Owned(format!(
                "{provider:?}:account-limit:{}:{}",
                limit.to_ascii_lowercase(),
                reset.to_ascii_lowercase()
            )),
            // Claude words one refused sign-in differently from one request
            // to the next, and signing in answers them all. Read from the
            // words alone, which the item it repeats has too.
            None if super::claude_login::ClaudeLogin::parse(text).is_some_and(|login| {
                provider == Provider::Claude && login.renewed_by_sign_in()
            }) =>
            {
                Cow::Borrowed("claude:sign-in")
            }
            // The adapter's report of an error and the item it repeats
            // are one failure.
            None => Cow::Borrowed(text),
        };
        let reason = if codex.is_some() {
            // Words that didn't tell the kind say something it doesn't.
            Some(Cow::Borrowed(text.trim()))
        } else {
            match kind {
                FailureKind::NoAllowance => {
                    super::no_allowance_reason(provider, text.trim_start()).map(Cow::Borrowed)
                }
                FailureKind::Blocked => {
                    // One that also ended the program is in the last blocked line
                    // it said that carries a reason beyond the refusal itself.
                    if runtime_report.starts_with(PROVIDER_EXITED) {
                        last_words
                            .iter()
                            .rev()
                            .filter(|line| {
                                let lower = line.to_ascii_lowercase();
                                BLOCKED_PATTERNS
                                    .iter()
                                    .any(|pattern| lower.contains(pattern))
                            })
                            .find_map(|line| refusal_reason(line))
                            .map(|reason| Cow::Owned(reason.to_owned()))
                    } else {
                        refusal_reason(&signal).map(|reason| Cow::Owned(reason.to_owned()))
                    }
                }
                _ => None,
            }
        };
        Some(Self {
            kind,
            key,
            summary,
            action,
            reset,
            reason,
            details: message,
        })
    }
}

pub const MISSING_CLAUDE_TRANSCRIPT: &str =
    "The saved Claude transcript is missing. Restore it to reopen this conversation.";

pub fn missing_claude_transcript(diagnostic: &str) -> String {
    format!("{MISSING_CLAUDE_TRANSCRIPT}\n\n{diagnostic}")
}

/// Display the reason and diagnostic separately. This does not assign retry
/// authority, which is carried by the startup refusal.
pub fn missing_claude_transcript_details(message: &str) -> Option<&str> {
    let (summary, diagnostic) = message.split_once("\n\n")?;
    (summary == MISSING_CLAUDE_TRANSCRIPT).then_some(diagnostic)
}

/// How the Claude adapter reports an assistant message the API marked as
/// failed: the error's code, then the message's own text, which the
/// transcript carries as well, marked by [`mark_provider_error`].
pub fn claude_error_report(code: &str, body: &str) -> String {
    if body.is_empty() {
        format!("Claude: {code}")
    } else {
        format!("Claude: {code}\n{body}")
    }
}

/// The code and message text of a [`claude_error_report`]. Only a code as
/// the API spells one, such as `invalid_request`, makes a report; other
/// text that opens with "Claude: " is prose.
pub fn claude_error_parts(message: &str) -> Option<(&str, &str)> {
    let rest = message.strip_prefix("Claude: ")?;
    let (code, body) = rest.split_once('\n').unwrap_or((rest, ""));
    (!code.is_empty()
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'))
    .then_some((code, body))
}

/// What the code of a Codex error says for certain, whatever its words do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexErrorCode {
    /// The account's allowance is spent.
    UsageLimit,
    Overloaded,
    /// Codex's own sign-in was refused.
    Unauthorized,
}

impl CodexErrorCode {
    const ALL: [Self; 3] = [Self::UsageLimit, Self::Overloaded, Self::Unauthorized];

    fn as_str(self) -> &'static str {
        match self {
            Self::UsageLimit => "usage_limit",
            Self::Overloaded => "overloaded",
            Self::Unauthorized => "unauthorized",
        }
    }

    fn kind(self) -> FailureKind {
        match self {
            Self::UsageLimit => FailureKind::AccountLimit,
            Self::Overloaded => FailureKind::Capacity,
            Self::Unauthorized => FailureKind::Authentication,
        }
    }
}

/// How the Codex adapter reports an error whose words leave its kind open: its
/// code, then `body`. Words that say it already are the whole report, so a
/// code never speaks over them.
pub fn codex_error_report(code: CodexErrorCode, body: String) -> String {
    if body.trim().is_empty() || Failure::parse(Provider::Codex, &body).is_some() {
        body
    } else {
        format!("Codex: {}\n{body}", code.as_str())
    }
}

/// The code and words of a [`codex_error_report`].
pub fn codex_error_parts(message: &str) -> Option<(CodexErrorCode, &str)> {
    let (name, body) = message.strip_prefix("Codex: ")?.split_once('\n')?;
    let code = CodexErrorCode::ALL
        .into_iter()
        .find(|code| code.as_str() == name)?;
    (!body.trim().is_empty()).then_some((code, body))
}

/// What a failure says in the provider's own words, without the envelope a
/// [`claude_error_report`] or a [`codex_error_report`] adds around them. The
/// report and the transcript item it repeats are one failure, so this is what
/// identifies it.
pub fn reported_text(message: &str) -> &str {
    if let Some((_, body)) = codex_error_parts(message) {
        return body;
    }
    match claude_error_parts(message) {
        Some((_, body)) if !body.trim().is_empty() => body,
        _ => message,
    }
}

/// A failure's message in one line: its first line of prose, or for a
/// provider's API error, the first sentence of what it says, which a raw
/// envelope would hide. "Request failed" stands for an API error that says
/// nothing a reader can use, such as a bare status or request body.
pub fn headline(message: &str) -> Cow<'_, str> {
    const FAILED: &str = "Request failed";
    let message = reported_text(message);
    let first = message
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim();
    let api_error = first.strip_prefix("API Error:").map(|tail| {
        // An HTTP status may lead what the provider says.
        let tail = tail.trim_start();
        let status = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        let after = &tail[status..];
        if status > 0
            && (after.is_empty()
                || after.starts_with(char::is_whitespace)
                || after.starts_with('{'))
        {
            after.trim_start()
        } else {
            tail
        }
    });
    let structured = first.starts_with(['{', '['])
        || api_error.is_some_and(|tail| tail.is_empty() || tail.starts_with(['{', '[']));
    if structured {
        let prefix: String = message.chars().take(8192).collect();
        return match classification_signal(&prefix) {
            Some((_, Cow::Owned(said))) if !said.trim().is_empty() => {
                Cow::Owned(first_sentence(&said))
            }
            _ => Cow::Borrowed(FAILED),
        };
    }
    match api_error {
        Some(said) => Cow::Owned(first_sentence(said)),
        None => Cow::Borrowed(first),
    }
}

/// Why a chat isn't connected, in a reader's words. What reports it is written
/// for whoever fixes cagents, and stays under Details. Empty where that is all
/// there is to say.
pub fn connection_cause(provider: Provider, message: &str) -> Cow<'_, str> {
    let program = provider.label();
    let says = |part: &str| message.contains(part);
    if says("Saved Claude history could not be opened without starting")
        || says("Exact native chat not found")
        || says("isn't running this conversation any more")
    {
        return format!("{program} stopped running for this chat.").into();
    }
    if says("The saved native conversation could not be reattached") {
        return format!("{program} couldn't be rejoined. Nothing it was doing was started again.")
            .into();
    }
    if says("Cannot join existing Codex daemon") {
        return "Codex can't be reached for this chat.".into();
    }
    if let Some(failure) = Failure::parse(provider, message) {
        let end = if failure.summary.ends_with('\u{2026}') {
            ""
        } else {
            "."
        };
        return format!("{}{end}", failure.summary).into();
    }
    const OURS: &[&str] = &[
        "actor",
        "admission",
        "attach",
        "daemon",
        "fixture",
        "handshake",
        "native",
        "proof",
        "protocol",
        "provider",
        "socket",
    ];
    let said = headline(message);
    if crate::control::says_unanswered(&said) {
        return format!("{program} couldn't be reached.").into();
    }
    let lower = said.to_ascii_lowercase();
    if OURS.iter().any(|word| lower.contains(word)) {
        return Cow::Borrowed("");
    }
    said
}

/// What happened and what to do next, where `message` is cagents' own report
/// of its workings rather than anything a provider said. Such a report is
/// written for whoever fixes cagents, and stays under Details.
pub fn internal_failure(provider: Provider, message: &str) -> Option<(String, &'static str)> {
    /// Words only cagents' own reports use. Each is a phrase, as a provider
    /// can say "native", "daemon" or "protocol" of something of its own.
    const OURS: &[&str] = &[
        "chat client command capacity",
        "closed its protocol stream",
        "command acknowledgement",
        "daemon identity",
        "daemon proof",
        "exact chat",
        "exact closed chat",
        "exact conversation",
        "exact native",
        "exact reattachment",
        "exact replacement",
        "exact reservation",
        "exact session",
        "exact source",
        "file changes request capacity",
        "native chat protocol",
        "native chat teardown",
        "native chat worker",
        "native holder",
        "native ownership",
        "native restart",
        "native startup",
        "native writer",
        "ownership acknowledgement",
        "provider actor",
        "provider stdin",
        "provider stdout",
        "search request capacity",
        "starting another writer",
        "terminal handoff",
        "text copy request capacity",
    ];
    // An envelope marks the provider's own words.
    if reported_text(message) != message
        || message.trim_start().starts_with(['{', '['])
        || message.trim_start().starts_with("API Error:")
    {
        return None;
    }
    let (_, name) = provider_marker(provider);
    let said = headline(message);
    if [COMMAND_UNACKNOWLEDGED, REQUEST_UNACKNOWLEDGED]
        .iter()
        .any(|lost| said.ends_with(lost))
    {
        return Some((
            format!("{name} hasn't confirmed this."),
            "It may still go through, so check the chat before trying again.",
        ));
    }
    let said = said.to_ascii_lowercase();
    if said == "chat command queue is full" {
        return Some((
            format!("{name} is still busy with earlier requests, so this wasn't done."),
            "Try again in a moment.",
        ));
    }
    if said.contains("already owns work") {
        return Some(("This chat is already running.".into(), ""));
    }
    OURS.iter()
        .any(|phrase| said.contains(phrase))
        .then(|| ("Something went wrong with this chat.".into(), ""))
}

/// The first sentence of a provider's prose, without a parenthesis that
/// only holds a link: the details keep the whole of it.
fn first_sentence(prose: &str) -> String {
    let line = prose
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim();
    let end = line
        .char_indices()
        .find(|&(at, c)| {
            matches!(c, '.' | '!' | '?')
                && line[at + 1..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
        .map_or(line.len(), |(at, c)| at + c.len_utf8());
    let mut sentence = String::with_capacity(end);
    let mut rest = &line[..end];
    while let Some(open) = rest.find(" (") {
        let inner = &rest[open + 2..];
        let Some(close) = inner.find(')') else {
            break;
        };
        let link = &inner[..close];
        sentence.push_str(&rest[..open]);
        if !((link.starts_with("https://") || link.starts_with("http://"))
            && !link.contains(char::is_whitespace))
        {
            sentence.push_str(&rest[open..open + 2 + close + 1]);
        }
        rest = &inner[close + 1..];
    }
    sentence.push_str(rest);
    sentence
}

/// A failure as one line for a listing: what it means when it is a known
/// kind, such as a usage limit and its reset, and otherwise its headline.
pub fn summary(provider: Provider, message: &str) -> Cow<'_, str> {
    match Failure::parse(provider, message) {
        Some(failure) => Cow::Owned(failure.summary),
        None => headline(message),
    }
}

/// [`summary`] for what is read long after `message` was written: without a
/// reset that only counted down from then.
pub fn standing_summary(provider: Provider, message: &str) -> Cow<'_, str> {
    match Failure::parse(provider, message) {
        Some(failure) if failure.reset.as_deref().is_some_and(counts_down) => {
            Cow::Owned(failure.without_reset().to_owned())
        }
        Some(failure) => Cow::Owned(failure.summary),
        None => headline(message),
    }
}

/// Whether a reported `reset` says how long is left, such as "in 3h 59m",
/// which is true only as it is written.
pub fn counts_down(reset: &str) -> bool {
    reset.starts_with("in ")
}

/// How long a reported `reset` that [counts down](counts_down) leaves, such as
/// "in 3d 3h 59m" or "in 3h27m12s", the largest unit first.
pub fn countdown(reset: &str) -> Option<Duration> {
    let mut rest = reset.strip_prefix("in ")?.trim();
    let mut seconds = 0_u64;
    let mut last: Option<u64> = None;
    while !rest.is_empty() {
        let digits = rest.find(|character: char| !character.is_ascii_digit())?;
        let (number, tail) = rest.split_at(digits);
        let (unit, tail) = [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)]
            .into_iter()
            .find_map(|(name, unit)| Some((unit, tail.strip_prefix(name)?)))?;
        if last.is_some_and(|last| unit >= last) {
            return None;
        }
        last = Some(unit);
        seconds = seconds.checked_add(number.parse::<u64>().ok()?.checked_mul(unit)?)?;
        rest = tail.trim_start();
    }
    last.map(|_| Duration::from_secs(seconds))
}

/// Inspect only the provider error fields, never a quoted request, prompt, or
/// model payload. Known error types take precedence over incidental wording in
/// their message. Plain diagnostics keep the existing phrase-based behavior.
fn classification_signal(prefix: &str) -> Option<(Option<FailureKind>, Cow<'_, str>)> {
    let trimmed = prefix.trim_start();
    // Claude also renders HTTP failures as `API Error: 429 {"error": ...}`.
    // The status is an envelope, not evidence of an account failure by itself.
    let json = if trimmed.starts_with(['{', '[']) {
        Some(trimmed)
    } else {
        trimmed.strip_prefix("API Error:").and_then(|tail| {
            let (status, body) = tail.split_at(tail.find('{')?);
            (status.trim().is_empty() || status.trim().parse::<u16>().is_ok()).then_some(body)
        })
    };
    let Some(json) = json else {
        return Some((None, Cow::Borrowed(prefix)));
    };
    // A truncated/invalid structured error cannot safely be searched as prose:
    // doing so would promote request-body quotations into provider authority.
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let kind_of = |error: &serde_json::Value| {
        error
            .get("type")
            .and_then(serde_json::Value::as_str)
            .and_then(structured_kind)
            .or_else(|| {
                error
                    .get("code")
                    .and_then(serde_json::Value::as_str)
                    .and_then(structured_kind)
            })
    };
    let direct_kind = kind_of(&value);
    let direct_message = value.get("message").and_then(serde_json::Value::as_str);
    let generic_envelope = value.get("type").and_then(serde_json::Value::as_str) == Some("error");
    // A secondary raw `error` field cannot override an actual direct error.
    // Unwrap only a generic envelope or one without a direct kind/message.
    let error = if direct_kind.is_some() || (direct_message.is_some() && !generic_envelope) {
        &value
    } else {
        value
            .get("error")
            .filter(|error| error.is_object() || error.is_string())
            .unwrap_or(&value)
    };
    let kind = kind_of(error);
    let message = error
        .as_str()
        .or_else(|| error.get("message").and_then(serde_json::Value::as_str));
    if kind.is_none() && message.is_none() {
        return None;
    }
    Some((kind, Cow::Owned(message.unwrap_or_default().to_owned())))
}

const BLOCKED_PATTERNS: &[&str] = &[
    // Codex passes this on as "stream disconnected before completion:
    // Request blocked.", though the connection was fine.
    "request blocked",
    "request was blocked",
    "blocked by our safety systems",
    // Codex names the risk: cybersecurity or biological.
    "flagged for possible",
];

/// What a service's refusal of a request says beyond that it refused it,
/// without what the provider's program put before its words.
fn refusal_reason(signal: &str) -> Option<&str> {
    let signal = without_mode_notice(signal).unwrap_or(signal);
    let words = signal.trim();
    let words = words
        .strip_prefix("stream disconnected before completion:")
        .or_else(|| {
            let tail = words.strip_prefix("API Error:")?.trim_start();
            Some(tail.trim_start_matches(|c: char| c.is_ascii_digit()))
        })
        .unwrap_or(words)
        .trim();
    let first_line = words
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let bare = first_line.trim_end_matches('.').to_ascii_lowercase();
    (!matches!(
        bare.strip_prefix("your ").unwrap_or(&bare),
        "" | "request blocked" | "request was blocked"
    ))
    .then_some(words)
}

fn structured_kind(kind: &str) -> Option<FailureKind> {
    match kind {
        "rate_limit_error" | "insufficient_quota" => Some(FailureKind::AccountLimit),
        "authentication_error" | "invalid_api_key" => Some(FailureKind::Authentication),
        "overloaded_error" | "capacity_error" => Some(FailureKind::Capacity),
        "connection_error" | "api_connection_error" | "network_error" => {
            Some(FailureKind::Connection)
        }
        "interrupted_error" => Some(FailureKind::Interrupted),
        _ => None,
    }
}

/// What a "You've hit your … limit" message says was hit, up to "limit" on
/// the same line: empty for Claude's "You've hit your limit", "weekly" or
/// "monthly spend" for a named one. Any other "you've hit your" is not one.
fn reached_limit(signal: &str) -> Option<&str> {
    let lower = signal.to_ascii_lowercase();
    let start = after_you_have(&lower, "hit your ")?;
    let line = lower[start..].lines().next()?;
    if line.starts_with("limit") {
        return Some("");
    }
    let end = line.find(" limit")?;
    Some(&signal[start..start + end])
}

/// Where what follows "you've `did`" starts in lower-case `text`.
fn after_you_have(text: &str, did: &str) -> Option<usize> {
    ["you've ", "you’ve ", "you have "]
        .into_iter()
        .find_map(|you| {
            let marker = format!("{you}{did}");
            text.find(&marker).map(|at| at + marker.len())
        })
}

/// The name of the limit reached where Antigravity says that a quota ran out.
/// It counts Gemini and third-party models apart, and says "this model"
/// without naming it: neither says that the account's other models are out.
fn antigravity_quota(signal: &str) -> Option<&str> {
    /// More words than these are a sentence, not a quota's name.
    const MOST_WORDS: usize = 6;
    let lower = signal.to_ascii_lowercase();
    if lower.contains("third-party quota reached")
        || lower.contains("third-party usage limit reached")
    {
        return Some("third-party model");
    }
    if lower.contains("exhausted your quota on this model") {
        return Some("model");
    }
    if lower.contains("exhausted your quota") || lower.contains("individual quota reached") {
        return Some("usage");
    }
    // "You've reached your quota limit.", which may name the quota.
    let start = after_you_have(&lower, "reached your ")?;
    let end = start + lower[start..].lines().next()?.find("quota limit")?;
    let named = signal[start..end].trim_end();
    if named.split_whitespace().count() > MOST_WORDS {
        return None;
    }
    if lower[start..end].starts_with("third-party") {
        return Some("third-party model");
    }
    Some(match limit_name(Some(named)) {
        // A model's name that is no plain one, such as "Gemini 3 Pro (High)".
        "usage" if model_limit(named) => "model",
        name => name,
    })
}

/// The name a summary gives a reached limit: a plain name of at most three
/// words, such as "weekly", "Opus" or "Fable 5.2", or else "usage".
fn limit_name(reached: Option<&str>) -> &str {
    reached
        .filter(|name| {
            !name.is_empty()
                && name.split(' ').count() <= 3
                && name.split(' ').all(|word| {
                    !word.is_empty()
                        && (word.chars().all(|c| c.is_ascii_alphabetic()) || is_version(word))
                })
        })
        .unwrap_or("usage")
}

/// Whether `word` is a model version, such as "5" or "5.2".
fn is_version(word: &str) -> bool {
    word.split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// What to do about the limit `limit_name` named. Claude names a model's
/// limit by the model, capitalized - "Opus limit", "Fable limit" - and an
/// account's in lower case - "weekly limit", "5-hour limit". A model's limit
/// leaves the account's other models usable. Account-aware reset controls
/// are added by the interface when an available reset covers this limit.
fn limit_action(provider: Provider, limit: &str) -> &'static str {
    if model_limit(limit) || counts_models_apart(provider) {
        "Choose another model or account, or wait for the reported reset."
    } else {
        "Wait for the reported reset or choose another account."
    }
}

/// Whether `provider` counts some of its models' usage apart from the others',
/// so that a limit named as the account's may still leave another model.
pub fn counts_models_apart(provider: Provider) -> bool {
    provider == Provider::Antigravity
}

/// Whether a reached limit's `name` is a model's rather than an account's: the
/// model's own, or "model" where the provider didn't say which.
pub fn model_limit(name: &str) -> bool {
    name.starts_with(|character: char| character.is_ascii_uppercase()) || name.ends_with("model")
}

/// Whether the daemon's classified usage-limit summary describes ordinary
/// account quota, without naming a model.
pub fn account_wide_limit(summary: &str) -> bool {
    reached_limit_name(summary).is_some_and(|name| !model_limit(name))
}

/// The name of the limit a classified usage-limit `summary` says was reached,
/// such as "weekly" or "Opus", where it says more than that usage ran out.
pub fn named_limit(summary: &str) -> Option<&str> {
    reached_limit_name(summary).filter(|name| *name != "usage")
}

/// The name of the limit a classified usage-limit `summary` says was reached.
/// The summary may go on with when it resets.
#[doc(hidden)]
pub fn reached_limit_name(summary: &str) -> Option<&str> {
    let reached = summary.split_once(" · ").map_or(summary, |(name, _)| name);
    reached
        .split_once(' ')
        .and_then(|(_, text)| text.strip_suffix(" limit reached"))
        .filter(|name| !name.is_empty())
}

/// When a provider at capacity says to try again, in its words: "in 30
/// seconds", "at 11:11 AM".
fn reported_retry(message: &str) -> Option<String> {
    const MARKER: &str = "try again ";
    let lower = message.to_ascii_lowercase();
    let at = ["try again in ", "try again at "]
        .into_iter()
        .filter_map(|marker| lower.find(marker))
        .min()?;
    let said = first_sentence(&message[at + MARKER.len()..]);
    let said = said.trim_end_matches(['.', '!', '?']);
    (said.chars().count() <= 64
        && said.chars().any(|c| c.is_ascii_digit())
        && !said.chars().any(char::is_control))
    .then(|| said.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Keep the actual provider message's reported clock/date/zone rather than
/// guessing a local reset or parsing an HTTP code as account authority.
/// Diagnostic tails are not part of the human reset label or its semantic key:
/// a parenthesis after the reset is kept only when it names a time zone, so
/// "(America/Vancouver) (error type rate_limit, HTTP 429, …)" keeps the zone.
fn reported_reset(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    // Codex says "… Try again at Nov 8th, 2026 11:11 AM."
    let (at, marker) = ["resets at ", "resets ", "reset at ", "try again at "]
        .into_iter()
        .filter_map(|marker| lower.find(marker).map(|at| (at, marker)))
        .min_by_key(|(at, _)| *at)?;
    let tail = &message[at + marker.len()..];
    let line = tail.lines().next()?.split(" · ").next()?;
    let mut parts = line.split(" (");
    let mut kept = parts.next()?.trim().to_owned();
    for part in parts {
        let Some(zone) = part.trim_end().trim_end_matches('.').strip_suffix(')') else {
            break;
        };
        if !is_zone(zone) {
            break;
        }
        kept.push_str(" (");
        kept.push_str(zone);
        kept.push(')');
    }
    let line = kept.trim_end_matches('.');
    if line.is_empty()
        || line.chars().count() > 128
        || !line.chars().any(|c| c.is_ascii_digit())
        || line.chars().any(char::is_control)
    {
        return None;
    }
    Some(line.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Whether a parenthesis after a reset names its time zone, such as "UTC",
/// "America/Vancouver", "Etc/GMT+8" or "Pacific Time", rather than adding
/// diagnostics such as "error type rate_limit, HTTP 429".
fn is_zone(text: &str) -> bool {
    let words: Vec<_> = text.split(' ').collect();
    !text.is_empty()
        && words.iter().all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '+' | '-' | ':'))
                && (words.len() == 1 || word.starts_with(|c: char| c.is_ascii_uppercase()))
        })
}

/// What became of a request cagents could not deliver, such as one Claude's
/// retained conversation process could not confirm or take, as the daemon
/// reports it, and what the person can do.
/// Each text is one sentence of outcome and one of next step, so a notice can
/// show the step as its guidance instead of a generic one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryOutcome {
    pub summary: &'static str,
    pub action: &'static str,
    /// Whether the request may still have gone through, rather than
    /// certainly not.
    pub unknown: bool,
    /// Whether this answers one send and leaves the conversation as it was,
    /// rather than describing the conversation: sending again, perhaps after
    /// a moment or with a smaller message, is all it asks.
    pub notice: bool,
}

macro_rules! delivery_unknown {
    (unknown) => {
        true
    };
    (refused) => {
        false
    };
}

macro_rules! delivery_notice {
    (send) => {
        true
    };
    (conversation) => {
        false
    };
}

/// Said when a reader goes to messages that nothing kept as their chat ended.
/// Those that were kept can still be read, so nothing failed.
pub const HISTORY_NOT_KEPT: &str =
    "This part of the chat can't be shown now that the chat has ended.";

/// [`HISTORY_NOT_KEPT`] of a chat that is only paused, whose agent has those
/// messages once a message resumes it.
pub const HISTORY_NOT_KEPT_PAUSED: &str =
    "This part of the chat can't be shown while the chat is paused. Send a message to resume it.";

/// Said when a reader goes to messages of a chat that has ended, and what its
/// provider saved of it is gone. No agent can bring them back either.
pub const HISTORY_NOT_SAVED: &str = "These messages are no longer saved.";

/// Whether a reader was refused with `reason` only because nothing there can
/// read those messages: they were not kept as the agent stopped, it died and
/// its helper serves nothing more, or what its provider saved is gone. Asking
/// again can't help, at least until an agent runs.
pub fn history_not_kept(reason: &str) -> bool {
    matches!(
        reason,
        HISTORY_NOT_KEPT | HISTORY_NOT_KEPT_PAUSED | HISTORY_NOT_SAVED | delivery::CLOSING_INPUT
    )
}

/// Answers a reader whose window has no page before it. A pane knows this
/// refusal by its text, as older ones do, and says nothing of it.
pub const NO_EARLIER_TRANSCRIPT: &str = "No earlier transcript is available";

/// A command other than a message that the conversation took and did not
/// answer in time: the provider may still carry it out.
pub const COMMAND_UNACKNOWLEDGED: &str =
    "Provider command acknowledgement timed out; do not retry blindly";

/// A request other than a message that the background service took and did
/// not answer in time.
pub const REQUEST_UNACKNOWLEDGED: &str =
    "Chat request acknowledgement timed out; do not retry blindly";

/// Why a conversation takes no settings while it is about to be given the ones
/// it had. A window compares it, and asks again.
pub const SETTINGS_ON_THE_WAY: &str =
    "The conversation is starting again. Change its settings once it has.";

/// Whether a command that failed with `reason` may have been carried out all
/// the same: its answer was lost, rather than a refusal given.
pub fn unacknowledged(reason: &str) -> bool {
    [COMMAND_UNACKNOWLEDGED, REQUEST_UNACKNOWLEDGED]
        .iter()
        .any(|lost| reason.ends_with(lost))
        || DeliveryOutcome::parse(reason).is_some_and(|outcome| outcome.unknown)
}

/// Each outcome names whether the request may have gone through (`unknown`)
/// or certainly did not (`refused`), and whether it answers one `send` or
/// describes the `conversation`.
/// A fresh input reached the exact attachment after its idle retirement.
pub const PARKED_BEFORE_INPUT: &str = "The provider paused before taking this input.";

macro_rules! delivery_outcomes {
    ($($(#[$doc:meta])* $kind:ident $scope:ident $name:ident: $summary:literal, $action:literal;)*) => {
        /// The texts of every [`DeliveryOutcome`].
        pub mod delivery {
            $($(#[$doc])* pub const $name: &str = concat!($summary, " ", $action);)*
            /// The outcome named `name`, as a fixture names it.
            #[cfg(debug_assertions)]
            pub fn named(name: &str) -> Option<&'static str> {
                match name {
                    $(stringify!($name) => Some($name),)*
                    _ => None,
                }
            }
            pub(super) const ALL: &[(&str, super::DeliveryOutcome)] = &[$((
                $name,
                super::DeliveryOutcome {
                    summary: $summary,
                    action: $action,
                    unknown: delivery_unknown!($kind),
                    notice: delivery_notice!($scope),
                },
            )),*];
        }
    };
}

delivery_outcomes! {
    /// An input whose delivery was never confirmed, settled as not sent.
    refused send UNCONFIRMED_INPUT: "Claude couldn't accept this in time, so it was not sent.", "Try again.";
    /// The caller stopped waiting while the outcome is still unknown.
    unknown send UNACKNOWLEDGED_INPUT: "Claude hasn't confirmed this yet.",
        "It may still go through, so check the conversation before trying again.";
    /// An answer whose outcome is still unknown when its caller stops waiting.
    unknown send UNACKNOWLEDGED_ANSWER: "Claude hasn't confirmed this answer yet.",
        "It may still go through, so check the conversation before answering again.";
    /// A stop whose outcome is still unknown when its caller stops waiting.
    unknown send UNACKNOWLEDGED_STOP: "Claude hasn't confirmed the stop yet.",
        "It may still take effect, so check the conversation before trying again.";
    /// A delivery whose acknowledgement was lost before it could be saved.
    unknown send LOST_DELIVERY_OUTCOME: "The outcome of this message could not be confirmed.",
        "It may have gone through. Check the conversation before sending it again.";
    /// The outcome of work already admitted could not be recorded.
    unknown send DELIVERY_HISTORY_UNAVAILABLE: "Message delivery history is unavailable.",
        "Check the conversation before sending this message again.";
    /// The daemon could not check or reserve the key before sending the message.
    refused send DELIVERY_NOT_SENT: "Message delivery history is unavailable, so your message wasn't sent.",
        "Try sending it again in a moment.";
    /// A new input while an earlier one is still unconfirmed.
    refused send UNSETTLED_INPUT: "Claude hasn't confirmed the previous request yet, so this was not sent.",
        "Try again in a moment.";
    /// Every new input while Claude has not settled an unconfirmed one for a
    /// long while. It lifts on its own once Claude settles it.
    refused send UNSETTLEABLE_INPUT: "Claude still hasn't confirmed an earlier request, so this was not sent.",
        "Try again later. If this keeps happening, close and reopen the conversation.";
    /// Every new input once Claude has refused, for good, to settle an
    /// unconfirmed one, or cannot settle inputs at all.
    refused conversation UNRESOLVABLE_INPUT: "Claude can't settle an earlier request, so this was not sent.",
        "Close and reopen the conversation to continue.";
    /// Pending inputs once the proxy stopped before their outcome was known.
    unknown conversation STOPPED_INPUT: "Claude's conversation process stopped before confirming this, so it may or may not have gone through.",
        "Check the conversation before trying again.";
    /// A new input while the proxy reattaches to its helper.
    refused send RECONNECTING_INPUT: "The agent is still reconnecting to this conversation, so this was not sent.",
        "Try again in a moment.";
    /// A new input beyond the requests already waiting.
    refused send CROWDED_INPUT: "Too many requests are waiting for Claude, so this was not sent.",
        "Try again in a moment.";
    /// A new input while completed ones are still being retired.
    refused send RETIRING_INPUT: "The agent is still finishing earlier requests, so this was not sent.",
        "Try again in a moment.";
    /// A message for an idle conversation that met a turn begun just before
    /// it, where the provider keeps no queue for it to wait in.
    refused send TURN_BEGAN: "The agent had just begun another turn, so this was not sent.",
        "Send it again when that turn has ended.";
    /// An input too large for one protocol frame.
    refused send OVERSIZED_INPUT: "This is too large, so it was not sent.",
        "Shorten it or split it into smaller messages.";
    /// A request from a window the conversation stopped serving, as when it
    /// restarted and the window has not reconnected to the new one yet.
    refused send DETACHED_REQUEST: "This window isn't connected to the conversation right now, so this was not sent.",
        "Reconnect the conversation, then try again.";
    /// A request to an agent whose conversation restarted when the agent
    /// could not safely move to the new one, as when nothing proved the
    /// earlier one had stopped.
    refused send UNFOLLOWED_RESTART: "This conversation restarted, and its agent couldn't safely move to the new one, so this was not sent.",
        "Try again. If this keeps happening, close and reopen the conversation.";
    /// An input to a helper whose conversation is closing.
    refused conversation CLOSING_INPUT: "Claude's conversation is closing, so this was not sent.",
        "Reopen the conversation to continue.";
    /// An input to a helper handing its conversation to an updated daemon.
    refused send HANDOVER_INPUT: "Claude's conversation is moving to the updated cagents service, so this was not sent.",
        "Try again in a moment.";
    /// An input after the helper lost track of earlier outcomes.
    refused conversation DISCONTINUOUS_INPUT: "Claude can't confirm earlier work in this conversation, so this was not sent.",
        "Start a new conversation to continue.";
    /// An input whose frame arrived altered.
    refused send DAMAGED_INPUT: "This request was damaged on its way to Claude, so it was not sent.",
        "Try again.";
    /// An intact input that the helper's protocol does not describe.
    refused conversation UNSUPPORTED_INPUT: "Claude's conversation process doesn't support this request, so it was not sent.",
        "Close and reopen the conversation to continue.";
    /// Any input once the proxy has stopped.
    refused conversation UNAVAILABLE_INPUT: "Claude's conversation process is no longer reachable, so this was not sent.",
        "Close and reopen the conversation to continue.";
    /// A send that needed an automatic account switch the daemon refused
    /// while it finished another operation. The conversation stayed on its
    /// account, and the message is still in the composer, so sending again
    /// is the retry.
    refused send ACCOUNT_SWITCH_BUSY: "cagents was busy and couldn't switch accounts, so your message wasn't sent.",
        "Send it again in a moment.";
    /// A send that needed an automatic account switch, when the daemon took
    /// the connection but never answered it, and as far as is known the
    /// conversation stayed on its account; the daemon may be hung, which the
    /// daemon health banner reports with its own restart.
    refused send ACCOUNT_SWITCH_UNANSWERED: "Couldn't switch accounts in time, so your message wasn't sent.",
        "Send it again.";
    /// A send that needed an automatic account switch, when no daemon could
    /// be reached to ask: its socket was missing or refused the connection,
    /// the connection closed before its handshake, or it speaks another
    /// protocol. Nothing was asked, so the conversation stayed on its
    /// account; a daemon that is gone or mismatched has its own banner.
    refused send ACCOUNT_SWITCH_UNREACHED: "Couldn't switch accounts, so your message wasn't sent.",
        "Send it again.";
}

impl DeliveryOutcome {
    /// The outcome whose exact text `message` is.
    pub fn parse(message: &str) -> Option<Self> {
        let message = message.trim();
        delivery::ALL
            .iter()
            .find(|(text, _)| *text == message)
            .map(|(_, outcome)| *outcome)
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    /// Every report of permissions is told as one, and what else the same
    /// adapters report in nearly the same words is not.
    #[test]
    fn only_reports_of_permissions_are_told_as_such() {
        let why = "not now";
        let mut of_permissions = vec![
            permission::change_failed(why),
            permission::read_failed(why),
            permission::change_unconfirmed(),
            permission::change_unread(why),
            permission::not_applied("permission rule"),
            permission::not_removed("Auto context entry"),
            permission::mode_refused(why),
            permission::mode_not_entered("YOLO", why),
            permission::mode_not_saved(why),
            permission::mode_unsafe(why),
            permission::mode_unprotected(why),
            permission::mode_not_preserved(why),
            permission::account_settings_unread(why),
            permission::NO_ACCOUNT_DIRECTORY.to_owned(),
            permission::RULES_MISSING.to_owned(),
            permission::mode_not_changed(why),
        ];
        let mut of_others = vec![
            "Claude set_model: not now".to_owned(),
            "API Error: 529 overloaded_error".to_owned(),
            // Of the message that wasn't sent.
            "The permission mode wasn't changed, so this wasn't sent.".to_owned(),
            format!("{}{why}", super::super::CODEX_REFUSED_PREFIX),
        ];
        for agent in ["Antigravity", "Muse"] {
            of_permissions.extend([
                setting::not_changed(agent, setting::MODE, "plan", why),
                setting::not_offered(agent, setting::MODE, "plan"),
                setting::not_confirmed(agent, setting::PERMISSION_MODE, "plan"),
            ]);
            for what in ["model", "reasoning level"] {
                of_others.extend([
                    setting::not_changed(agent, what, "high", why),
                    setting::not_offered(agent, what, "high"),
                    setting::not_confirmed(agent, what, "high"),
                ]);
            }
        }
        for message in of_permissions {
            assert!(permission::is_reported(&message), "{message}");
        }
        for message in of_others {
            assert!(!permission::is_reported(&message), "{message}");
        }
    }

    #[test]
    fn missing_transcript_diagnostic_round_trips_without_claiming_unrelated_messages() {
        let details = "No file exists at the saved path.\n\nCheck the original account.";
        let message = missing_claude_transcript(details);
        assert_eq!(missing_claude_transcript_details(&message), Some(details));
        assert_eq!(
            missing_claude_transcript_details(MISSING_CLAUDE_TRANSCRIPT),
            None
        );
        assert_eq!(
            missing_claude_transcript_details(&format!("A different refusal.\n\n{details}")),
            None
        );
    }

    #[test]
    fn delivery_outcomes_split_into_their_outcome_and_next_step() {
        assert_eq!(
            DeliveryOutcome::parse(delivery::UNACKNOWLEDGED_INPUT),
            Some(DeliveryOutcome {
                summary: "Claude hasn't confirmed this yet.",
                action: "It may still go through, so check the conversation before trying again.",
                unknown: true,
                notice: true,
            })
        );
        for (index, (text, outcome)) in delivery::ALL.iter().enumerate() {
            assert_eq!(DeliveryOutcome::parse(text), Some(*outcome), "{text}");
            assert!(outcome.summary.ends_with('.') && outcome.action.ends_with('.'));
            assert!(
                delivery::ALL[..index]
                    .iter()
                    .all(|(other, _)| other != text),
                "{text} is listed twice"
            );
        }
        // A provider failure's keywords never claim an outcome's text.
        for (text, _) in delivery::ALL {
            for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
                assert!(Failure::parse(provider, text).is_none(), "{text}");
            }
        }
        // Only the exact text is recognised, never a quotation of it.
        assert_eq!(
            DeliveryOutcome::parse(&format!("Claude said: {}", delivery::UNCONFIRMED_INPUT)),
            None
        );
    }

    #[test]
    fn unavailable_delivery_history_distinguishes_refusal_from_an_unknown_outcome() {
        let refused = DeliveryOutcome::parse(delivery::DELIVERY_NOT_SENT).unwrap();
        assert!(refused.notice);
        assert!(!refused.unknown);
        let unacknowledged =
            DeliveryOutcome::parse(delivery::DELIVERY_HISTORY_UNAVAILABLE).unwrap();
        assert!(unacknowledged.notice);
        assert!(unacknowledged.unknown);
    }

    /// A turn an ACP provider refused for a login with no allowance says so,
    /// keeps the provider's reason in view, and is not a usage limit even
    /// when the reason mentions a quota.
    #[test]
    fn a_login_with_no_allowance_keeps_the_provider_s_reason() {
        let reason = "model request failed: 402 Payment Required: quota exceeded for this login";
        let message = format!("{}{reason}", crate::chat::ACP_NO_ALLOWANCE_PREFIX);
        let failure = Failure::parse(Provider::Muse, &message).unwrap();
        assert_eq!(failure.kind, FailureKind::NoAllowance);
        assert_eq!(failure.summary, "Muse has no usage available on this login");
        assert_eq!(failure.reason.as_deref(), Some(reason));
        assert_eq!(failure.reset, None);
        // Only an ACP adapter's own words are one; a quotation is not.
        assert_ne!(
            Failure::parse(Provider::Claude, &message).map(|failure| failure.kind),
            Some(FailureKind::NoAllowance)
        );
        assert_ne!(
            Failure::parse(Provider::Muse, &format!("It said: {message}"))
                .map(|failure| failure.kind),
            Some(FailureKind::NoAllowance)
        );
    }

    /// A missing provider's report names it and how it was looked for, and
    /// is recognised only as the whole text.
    #[test]
    fn a_missing_provider_report_names_the_provider_and_is_recognized() {
        let report = provider_not_installed("codex");
        assert_eq!(
            report,
            "Codex couldn't start: no executable `codex` was found on the PATH cagents starts agents with."
        );
        assert_eq!(not_installed_provider(&report), Some(Provider::Codex));
        // A program named by its path is looked for there, not on PATH.
        let claude = provider_not_installed("/opt/bin/claude");
        assert_eq!(
            claude,
            "Claude Code couldn't start: no executable `/opt/bin/claude` exists."
        );
        assert_eq!(not_installed_provider(&claude), Some(Provider::Claude));
        // A program cagents doesn't know is named as it is, and names no provider.
        let other = provider_not_installed("wrapper");
        assert!(other.starts_with("wrapper couldn't start:"));
        assert_eq!(not_installed_provider(&other), None);
        // Text quoting the report is not one.
        assert_eq!(not_installed_provider(&format!("Earlier: {report}")), None);
        assert!(!is_notice(&report));
        let parsed = Failure::parse(Provider::Claude, &claude)
            .expect("missing provider report parses as NotInstalled");
        assert_eq!(parsed.kind, FailureKind::NotInstalled);
        assert_eq!(parsed.summary, "Claude Code isn't installed");
        assert_eq!(
            connection_cause(Provider::Claude, &claude),
            "Claude Code isn't installed."
        );
    }

    /// A chat can run another executable than the provider's terminal does.
    #[test]
    fn a_missing_chat_executable_is_reported_as_its_provider() {
        let report = provider_not_installed("vibe-acp");
        assert_eq!(
            report,
            "Mistral Vibe couldn't start: no executable `vibe-acp` was found on the PATH cagents starts agents with."
        );
        let named = provider_not_installed("/opt/bin/vibe-acp");
        for report in [&report, &named] {
            assert_eq!(not_installed_provider(report), Some(Provider::Vibe));
            assert!(is_launch_failure(Provider::Vibe, report));
            let parsed = Failure::parse(Provider::Vibe, report).expect("a known failure");
            assert_eq!(parsed.kind, FailureKind::NotInstalled);
            assert_eq!(parsed.summary, "Mistral Vibe isn't installed");
        }
        assert!(is_launch_failure(
            Provider::Vibe,
            "Cannot start vibe-acp: Permission denied (os error 13)"
        ));
    }

    #[test]
    fn launch_failure_recognizes_missing_or_unexecutable_provider_without_tool_false_positives() {
        for provider in Provider::ALL {
            let exe = provider.executable();
            let missing = provider_not_installed(exe);
            assert!(is_launch_failure(provider, &missing), "{provider:?}");
            let wrapped = format!("Cannot reopen the agent's conversation: {missing}");
            assert!(is_launch_failure(provider, &wrapped), "{provider:?}");
            let denied = format!("Cannot start /opt/bin/{exe}: Permission denied (os error 13)");
            assert!(is_launch_failure(provider, &denied), "{provider:?}");
            let wrapped_denied = format!("Cannot reopen the agent's conversation: {denied}");
            assert!(is_launch_failure(provider, &wrapped_denied), "{provider:?}");
            let bad_exec = format!("Cannot start {exe}: Exec format error (os error 8)");
            assert!(is_launch_failure(provider, &bad_exec), "{provider:?}");
            let bad_interp = format!("Cannot start {exe}: bad interpreter: No such file");
            assert!(is_launch_failure(provider, &bad_interp), "{provider:?}");
        }
        // Wrong provider does not match.
        assert!(!is_launch_failure(
            Provider::Claude,
            &provider_not_installed("codex")
        ));
        assert!(!is_launch_failure(
            Provider::Codex,
            "Cannot start claude: Permission denied (os error 13)"
        ));
        // Ordinary tool/turn errors do not match.
        assert!(!is_launch_failure(
            Provider::Claude,
            "Cannot start server: Permission denied (os error 13)"
        ));
        assert!(!is_launch_failure(
            Provider::Claude,
            "Cannot start claude: invalid argument --foo"
        ));
        assert!(!is_launch_failure(
            Provider::Claude,
            "Tool bash failed: No such file or directory"
        ));
        assert!(!is_launch_failure(
            Provider::Claude,
            "Provider exited with exit status: 1\nProvider stderr (last 16 KiB): permission denied"
        ));
    }

    /// The provider's report above it still counts as it did alone.
    #[test]
    fn a_permission_mode_still_to_come_is_no_failure_of_the_conversation() {
        let unconfirmed = mode_unconfirmed(Provider::Codex, "readOnly", "yolo");
        assert_eq!(
            unconfirmed,
            "Codex didn't confirm Read only, so this chat still has YOLO. To clear this, choose any permission mode."
        );
        let untaken = format!("This chat's permission mode should be Plan. {MODE_UNTAKEN}");
        let used_last = mode_used_last(Provider::Codex, Some("readOnly"), "workspaceWrite");
        assert_eq!(
            used_last,
            "This chat was last used with Read only, so it has that now. To go back to Workspace write, choose it."
        );
        let own = mode_used_last(Provider::Codex, None, "yolo");
        for says in [untaken, unconfirmed, used_last, own, FORK_WITH_LESS.into()] {
            assert_eq!(without_mode_notice(&says), None);
            assert!(is_notice(&says));
            let both = format!("It broke\nbadly\n{says}");
            assert_eq!(without_mode_notice(&both), Some("It broke\nbadly"));
            assert!(!is_notice(&both));
        }
        assert_eq!(without_mode_notice("It broke"), Some("It broke"));
    }

    #[test]
    fn a_permission_mode_that_is_set_is_no_failure_of_the_conversation() {
        let set = format!("{MODE_SET} a part of it isn't applied (one\ntwo). Choose it again.");
        assert!(says_mode_set(&set) && is_notice(&set));
        assert!(!answers_one_send(&set));
        // Another one is to come since.
        let both = format!("{set}\nThis chat's permission mode should be Plan. {MODE_UNTAKEN}");
        assert_eq!(without_mode_notice(&both), Some(set.as_str()));
        assert!(is_notice(&both));
        assert!(!is_notice("The permission mode wasn't changed."));
        assert!(!is_notice(&format!("Codex said: {set}")));
    }

    /// The message stays in the composer, and the answer above it is as
    /// finished as it was.
    #[test]
    fn a_full_disk_refuses_the_send_and_not_the_conversation() {
        use crate::terminal_ipc::DISK_FULL;
        assert!(answers_one_send(DISK_FULL) && is_notice(DISK_FULL));
        // A tool that found no room failed in the conversation.
        assert!(!is_notice("No space left on device (os error 28)"));
        assert!(!is_notice(&format!("Claude said: {DISK_FULL}")));
    }

    /// A refused switch's report keeps the daemon's reason after its summary,
    /// is a notice rather than the conversation's error, and is recognised
    /// only when it opens the text.
    #[test]
    fn a_refused_switch_report_keeps_its_reason_after_the_summary() {
        let reason = "The original conversation changed or has another live owner; account switching was paused";
        let report = account_switch_refused(reason);
        assert_eq!(account_switch_refusal_reason(&report), Some(reason));
        assert!(answers_one_send(&report));
        assert!(is_notice(&report));
        assert!(DeliveryOutcome::parse(&report).is_none());
        let picked = account_move_refused("Work", reason);
        assert!(answers_one_send(&picked) && is_notice(&picked));
        assert!(!answers_one_send(&account_move_refused("Work", " ")));
        assert!(!answers_one_send(&format!("Claude said: {picked}")));
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            assert!(Failure::parse(provider, ACCOUNT_SWITCH_REFUSED).is_none());
        }
        for other in [
            format!("Claude said: {report}"),
            ACCOUNT_SWITCH_REFUSED.to_owned(),
            account_switch_refused("  "),
            format!("{ACCOUNT_SWITCH_REFUSED} {reason}"),
        ] {
            assert_eq!(account_switch_refusal_reason(&other), None, "{other}");
            assert!(!answers_one_send(&other), "{other}");
        }
    }

    /// An outcome that answers one send is a notice: the conversation is as
    /// it was, and sending again is the way on. One that describes the
    /// conversation, which cannot take this or any later message as it is,
    /// stays its error.
    #[test]
    fn delivery_outcomes_answering_one_send_are_notices() {
        use delivery::*;
        let sends = [
            UNCONFIRMED_INPUT,
            UNACKNOWLEDGED_INPUT,
            UNACKNOWLEDGED_ANSWER,
            UNACKNOWLEDGED_STOP,
            LOST_DELIVERY_OUTCOME,
            DELIVERY_HISTORY_UNAVAILABLE,
            DELIVERY_NOT_SENT,
            UNSETTLED_INPUT,
            RECONNECTING_INPUT,
            CROWDED_INPUT,
            RETIRING_INPUT,
            TURN_BEGAN,
            OVERSIZED_INPUT,
            HANDOVER_INPUT,
            DAMAGED_INPUT,
            UNSETTLEABLE_INPUT,
            DETACHED_REQUEST,
            UNFOLLOWED_RESTART,
            ACCOUNT_SWITCH_BUSY,
            ACCOUNT_SWITCH_UNANSWERED,
            ACCOUNT_SWITCH_UNREACHED,
        ];
        let conversation = [
            STOPPED_INPUT,
            CLOSING_INPUT,
            DISCONTINUOUS_INPUT,
            UNSUPPORTED_INPUT,
            UNAVAILABLE_INPUT,
            UNRESOLVABLE_INPUT,
        ];
        // Every outcome is in exactly one of the two lists.
        assert_eq!(sends.len() + conversation.len(), ALL.len());
        for (text, outcome) in ALL {
            assert_eq!(
                outcome.notice,
                sends.contains(text),
                "{text} is classified as {}",
                if outcome.notice {
                    "a notice"
                } else {
                    "an error"
                }
            );
            assert_ne!(sends.contains(text), conversation.contains(text), "{text}");
            assert_eq!(answers_one_send(text), outcome.notice, "{text}");
            assert_eq!(is_notice(text), outcome.notice, "{text}");
            // Its surrounding whitespace aside, only the exact text counts.
            assert_eq!(answers_one_send(&format!("  {text}\n")), outcome.notice);
            assert!(!answers_one_send(&format!("Claude said: {text}")));
        }
        // The other notice is not a delivery outcome.
        let stopped = format!("{COMMAND_OUT_OF_MEMORY} It was retried.");
        assert!(is_notice(&stopped) && !answers_one_send(&stopped));
    }

    /// The runtime's record of a stopped command is recognized by its whole
    /// tuple, and reads as the failure its report describes.
    #[test]
    fn a_command_stop_notice_is_recognized_only_as_the_runtime_wrote_it() {
        let report =
            format!("{COMMAND_OUT_OF_MEMORY} systemd-oomd ended it; the agent carried on.");
        let notice = command_stop_notice("stop".into(), report.clone(), Some(7));
        assert_eq!(command_stop_text(&notice), Some(report.as_str()));
        assert_eq!(notice.at, Some(7));
        let failure =
            Failure::parse(Provider::Claude, command_stop_text(&notice).unwrap()).unwrap();
        assert_eq!(failure.kind, FailureKind::CommandOutOfMemory);
        // An older client heads it with the words a recognized one shows.
        let super::super::ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            ..
        } = &notice.content
        else {
            unreachable!()
        };
        assert_eq!(
            super::super::delivery_heading(*kind, from, sender, summary),
            failure.summary
        );
        // A teammate's delivery with the same words, or any other report, is
        // not the runtime's.
        let mut spoofed = notice.clone();
        spoofed.role = super::super::Role::User;
        assert_eq!(command_stop_text(&spoofed), None);
        let mut other = notice.clone();
        if let super::super::ItemContent::Delivery { body, .. } = &mut other.content {
            *body = "Something else".into();
        }
        assert_eq!(command_stop_text(&other), None);
        for (from, sender) in [("cagents", ""), (RUNTIME_NOTICE_FROM, "teammate")] {
            let mut named = notice.clone();
            if let super::super::ItemContent::Delivery {
                from: f, sender: s, ..
            } = &mut named.content
            {
                *f = from.into();
                *s = sender.into();
            }
            assert_eq!(command_stop_text(&named), None, "{from} {sender}");
        }
        assert!(!mark_provider_error(Provider::Claude, &mut notice.clone()));
    }

    #[test]
    fn explicit_provenance_requires_full_provider_tuple_and_preserves_original_item_identity() {
        let raw = "You've hit your limit · resets 1:30pm\nfull raw diagnostics";
        let mut item = super::super::Item {
            id: "stable-error:0".into(),
            role: super::super::Role::Assistant,
            content: super::super::ItemContent::Text {
                text: raw.into(),
                thinking: false,
                phase: super::super::Phase::Final,
            },
            at: Some(10),
            started_at: Some(5),
        };
        assert!(provider_error_text(Provider::Claude, &item).is_none());
        assert!(mark_provider_error(Provider::Claude, &mut item));
        assert_eq!(provider_error_text(Provider::Claude, &item), Some(raw));
        assert_eq!(
            provider_error_carrier(Provider::Claude, &item),
            Some("stable-error")
        );
        assert!(provider_error_carrier(Provider::Codex, &item).is_none());
        assert!(provider_error_carrier(Provider::Omp, &item).is_none());
        for id in [
            "unsuffixed",
            "carrier:",
            ":0",
            "carrier:not-index",
            "carrier:−1",
        ] {
            let mut malformed = item.clone();
            malformed.id = id.into();
            assert!(provider_error_carrier(Provider::Claude, &malformed).is_none());
        }
        assert_eq!(item.id, "stable-error:0");
        assert_eq!((item.at, item.started_at), (Some(10), Some(5)));
        assert!(provider_error_text(Provider::Codex, &item).is_none());
        let mut peer = item.clone();
        if let super::super::ItemContent::Delivery { sender, .. } = &mut peer.content {
            sender.clear();
        }
        assert!(provider_error_text(Provider::Claude, &peer).is_none());
        assert!(provider_error_carrier(Provider::Claude, &peer).is_none());
        let mut user = item.clone();
        user.role = super::super::Role::User;
        assert!(provider_error_text(Provider::Claude, &user).is_none());
    }

    #[test]
    fn capacity_gives_a_time_only_when_the_provider_does() {
        for (message, summary) in [
            (
                "API Error: 529 overloaded_error",
                "Claude is temporarily at capacity",
            ),
            (
                "Server is overloaded. Please try again later.",
                "Claude is temporarily at capacity",
            ),
            (
                "Server is overloaded. Try again in 30 seconds.",
                "Claude is temporarily at capacity · try again in 30 seconds",
            ),
            (
                "Server is overloaded. Try again at 11:11 AM. Request 4.",
                "Claude is temporarily at capacity · try again at 11:11 AM",
            ),
        ] {
            let failure = Failure::parse(Provider::Claude, message).unwrap();
            assert_eq!(failure.kind, FailureKind::Capacity);
            assert_eq!(failure.summary, summary);
            assert_eq!(failure.action, "");
        }
    }

    #[test]
    fn why_a_chat_is_not_connected_is_said_in_plain_words() {
        for (provider, message, cause) in [
            (
                Provider::Claude,
                "Saved Claude history could not be opened without starting a provider. Its exact conversation and draft are retained.",
                "Claude Code stopped running for this chat.",
            ),
            (
                Provider::Codex,
                "Cannot join existing Codex daemon at /run/example.socket: gone",
                "Codex can't be reached for this chat.",
            ),
            (
                Provider::Claude,
                "The daemon returned an invalid retired input queue",
                "",
            ),
            (
                Provider::Claude,
                "the background service did not answer within 70 s",
                "Claude Code couldn't be reached.",
            ),
            (
                Provider::Claude,
                "The project folder no longer exists.",
                "The project folder no longer exists.",
            ),
        ] {
            assert_eq!(connection_cause(provider, message), cause);
        }
    }

    #[test]
    fn only_reports_of_our_own_workings_are_put_in_plain_words() {
        let said = |message: &str| internal_failure(Provider::Claude, message);
        for lost in [COMMAND_UNACKNOWLEDGED, REQUEST_UNACKNOWLEDGED] {
            assert_eq!(
                said(lost),
                Some((
                    "Claude hasn't confirmed this.".into(),
                    "It may still go through, so check the chat before trying again."
                ))
            );
        }
        for (message, summary) in [
            (
                "Chat command queue is full",
                "Claude is still busy with earlier requests, so this wasn't done.",
            ),
            (
                "Chat already owns work; attach instead of starting another writer",
                "This chat is already running.",
            ),
            (
                "Native ownership update was not acknowledged",
                "Something went wrong with this chat.",
            ),
            (
                "Provider stdin stalled for 30 seconds",
                "Something went wrong with this chat.",
            ),
        ] {
            assert_eq!(said(message).unwrap().0, summary, "{message}");
        }
        // What a provider says, and a sentence that only quotes ours further
        // down, stay as they are.
        for message in [
            "",
            "Codex RPC error: the thread is closed",
            "Claude Code native binary not installed",
            "Provider returned error: model is overloaded",
            "Unsupported protocol version 7",
            "The model has reached its request capacity",
            "API Error: 400 {\"error\":{\"message\":\"exact conversation id required\"}}",
            "The first message arrived.\n\nChat command queue is full",
        ] {
            assert_eq!(said(message), None, "{message}");
        }
    }

    #[test]
    fn equivalent_limits_share_reset_identity_without_losing_raw_diagnostics() {
        let a = "You've hit your limit · resets 1:30pm (America/Los_Angeles)\nrequest-id: first";
        let b = "API Error: rate_limit_error; resets at 1:30pm (America/Los_Angeles)\nrequest-id: second";
        let first = Failure::parse(Provider::Claude, a).unwrap();
        let repeated = Failure::parse(Provider::Claude, b).unwrap();
        assert_eq!(first.kind, FailureKind::AccountLimit);
        assert_eq!(first.key, repeated.key);
        let stream = serde_json::json!({"type":"rate_limit_error", "message":"You've hit your limit · resets 1:30pm (America/Los_Angeles)", "request_id":"another"}).to_string();
        assert_eq!(
            first.key,
            Failure::parse(Provider::Claude, &stream).unwrap().key
        );
        assert_eq!(
            first.summary,
            "Claude usage limit reached · resets 1:30pm (America/Los_Angeles)"
        );
        assert_eq!(first.details, a);
        assert_eq!(repeated.details, b);
        assert_ne!(
            first.key,
            Failure::parse(
                Provider::Claude,
                "You've hit your limit · resets 2:30pm (America/Los_Angeles)"
            )
            .unwrap()
            .key
        );
    }

    #[test]
    fn a_named_limit_and_a_subagents_report_of_it_are_one_limit_with_its_reset() {
        // As Claude Code 2.1.296 reported one weekly limit: the parent's own
        // API error, and the failed Agent call of a subagent that hit it.
        let parent = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
        let agent = "Agent terminated early due to an API error: You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver) (error type rate_limit, HTTP 429, request id req_011, model sent to the API: claude-opus-5-5)";
        let parent = Failure::parse(Provider::Claude, parent).unwrap();
        let agent = Failure::parse(Provider::Claude, agent).unwrap();
        for failure in [&parent, &agent] {
            assert_eq!(failure.kind, FailureKind::AccountLimit);
            assert_eq!(
                failure.reset.as_deref(),
                Some("Nov 8, 8am (America/Vancouver)")
            );
            assert_eq!(
                failure.summary,
                "Claude weekly limit reached · resets Nov 8, 8am (America/Vancouver)"
            );
        }
        assert_eq!(parent.key, agent.key);
        for (raw, summary) in [
            (
                "You’ve hit your Opus limit · resets 3pm",
                "Claude Opus limit reached · resets 3pm",
            ),
            (
                "You have hit your monthly spend limit · resets Dec 1",
                "Claude monthly spend limit reached · resets Dec 1",
            ),
            (
                "You've hit your Fable limit · resets Nov 15, 8am (America/Vancouver)",
                "Claude Fable limit reached · resets Nov 15, 8am (America/Vancouver)",
            ),
            (
                "Agent terminated early due to an API error: You've hit your Fable 5.2 limit · resets Nov 15, 8am (America/Vancouver) (error type rate_limit, HTTP 429, request id req_012, model sent to the API: claude-fable-5-2)",
                "Claude Fable 5.2 limit reached · resets Nov 15, 8am (America/Vancouver)",
            ),
            (
                "You've hit your channel's monthly spend limit.",
                "Claude usage limit reached",
            ),
            (
                "Agent terminated early due to an API error: Request rejected (error type rate_limit, HTTP 429)",
                "Claude usage limit reached",
            ),
        ] {
            let failure = Failure::parse(Provider::Claude, raw).unwrap();
            assert_eq!(failure.kind, FailureKind::AccountLimit, "{raw}");
            assert_eq!(failure.summary, summary, "{raw}");
        }
        // Only a time zone's parenthesis belongs to the reset.
        for (raw, reset) in [
            (
                "You've hit your limit · resets 9:30pm (error type rate_limit)",
                "9:30pm",
            ),
            (
                "You've hit your limit · resets 9:30pm (UTC) (HTTP 429)",
                "9:30pm (UTC)",
            ),
            (
                "You've hit your limit · resets 9:30pm (Etc/GMT+8)",
                "9:30pm (Etc/GMT+8)",
            ),
            (
                "You've hit your limit · resets 9:30pm (Pacific Time)",
                "9:30pm (Pacific Time)",
            ),
            (
                "You've hit your limit · resets Nov 8 (America/Vancouver).",
                "Nov 8 (America/Vancouver)",
            ),
            ("You've hit your limit · resets 9:30pm (HTTP 429)", "9:30pm"),
        ] {
            let failure = Failure::parse(Provider::Claude, raw).unwrap();
            assert_eq!(failure.reset.as_deref(), Some(reset), "{raw}");
        }

        // "You've hit your" says nothing of a limit unless it names one.
        assert!(
            Failure::parse(Provider::Claude, "You've hit your stride")
                .is_none_or(|failure| failure.kind != FailureKind::AccountLimit)
        );
        // Two limits that reset together are still two limits.
        let weekly = Failure::parse(
            Provider::Claude,
            "You've hit your weekly limit · resets 3pm",
        );
        let opus = Failure::parse(Provider::Claude, "You've hit your Opus limit · resets 3pm");
        assert_ne!(weekly.unwrap().key, opus.unwrap().key);
    }

    /// The wordings are those in agy 1.6.1.
    #[test]
    fn antigravitys_spent_quotas_are_limits_and_one_models_is_not_the_accounts() {
        for (raw, limit, reset, account_wide) in [
            (
                "You have exhausted your quota on this model.",
                "model",
                None,
                false,
            ),
            (
                "Internal error: third-party quota reached",
                "third-party model",
                None,
                false,
            ),
            (
                "5-hour third-party usage limit reached",
                "third-party model",
                None,
                false,
            ),
            (
                "You've reached your Gemini 3 Pro (High) quota limit. Resets in 3h 59m.",
                "model",
                Some("in 3h 59m"),
                false,
            ),
            ("Individual quota reached", "usage", None, true),
            ("5-hour usage limit reached", "usage", None, true),
            ("You've reached your quota limit.", "usage", None, true),
            (
                "You've reached your weekly quota limit. Resets in 3d 3h 59m.",
                "weekly",
                Some("in 3d 3h 59m"),
                true,
            ),
        ] {
            let failure = Failure::parse(Provider::Antigravity, raw).unwrap();
            assert_eq!(failure.kind, FailureKind::AccountLimit, "{raw}");
            assert_eq!(failure.reset.as_deref(), reset, "{raw}");
            let name = format!("Antigravity {limit} limit reached");
            assert_eq!(
                failure.summary,
                reset.map_or_else(|| name.clone(), |reset| format!("{name} · resets {reset}")),
                "{raw}"
            );
            assert_eq!(account_wide_limit(&name), account_wide, "{raw}");
            // Another model may have quota even where the message names none.
            assert!(failure.action.contains("another model"), "{raw}");
            assert_eq!(failure.without_reset(), name, "{raw}");
            assert_eq!(standing_summary(Provider::Antigravity, raw), name, "{raw}");
        }
        for raw in [
            "You've reached your destination",
            "You haven't reached your weekly quota limit.",
            "You've reached your destination, so nothing more counts toward the quota limit.",
            "Your organization's prepaid balance is insufficient. Contact your administrator to add funds.",
        ] {
            assert!(
                Failure::parse(Provider::Antigravity, raw).is_none(),
                "{raw}"
            );
        }
        // The words are Antigravity's alone.
        assert!(
            Failure::parse(
                Provider::Claude,
                "You have exhausted your quota on this model."
            )
            .is_none()
        );
    }

    #[test]
    fn a_countdown_is_read_only_where_all_of_it_is_plain() {
        for (reset, left) in [
            ("in 3d 3h 59m", Some(273_540)),
            ("in 1h27m12s", Some(5_232)),
            ("in 3 hours", None),
            ("in 3min", None),
            ("in 3m 2h", None),
            ("in ", None),
        ] {
            assert!(counts_down(reset), "{reset}");
            assert_eq!(countdown(reset), left.map(Duration::from_secs), "{reset}");
        }
        assert!(!counts_down("Nov 8, 8am (America/Vancouver)"));
        // A moment stays true, so it stays in what a listing says.
        assert_eq!(
            standing_summary(
                Provider::Claude,
                "You've hit your weekly limit · resets 8am (UTC)"
            ),
            "Claude weekly limit reached · resets 8am (UTC)"
        );
    }

    /// Generic guidance names the remaining choices. Available reset actions
    /// depend on the account and are added by the interface.
    #[test]
    fn a_reached_limit_suggests_what_it_leaves_open() {
        let action = |raw: &str| Failure::parse(Provider::Claude, raw).unwrap().action;
        for raw in [
            "You've hit your Fable limit · resets Nov 15, 8am",
            "You've hit your Fable 5.2 limit · resets Nov 15, 8am",
        ] {
            assert!(!action(raw).contains("/limit-reset"), "{raw}");
            assert!(action(raw).contains("another model"), "{raw}");
        }
        let opus = action("You’ve hit your Opus limit · resets 3pm");
        assert!(opus.contains("another model"));
        assert!(!opus.contains("/limit-reset"));
        for raw in [
            "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)",
            "You've hit your limit · resets 2:30pm",
            "You've hit your 5-hour limit · resets 2:30pm",
        ] {
            assert_eq!(
                action(raw),
                "Wait for the reported reset or choose another account.",
                "{raw}"
            );
        }
    }

    #[test]
    fn a_summary_names_the_limit_where_it_is_more_than_usage() {
        for (summary, name, model) in [
            (
                "Claude weekly limit reached · resets Nov 8, 8am (America/Vancouver)",
                Some("weekly"),
                false,
            ),
            ("Claude Fable 5.2 limit reached", Some("Fable 5.2"), true),
            ("Codex usage limit reached · resets 3pm", None, false),
            ("Claude isn't signed in", None, false),
        ] {
            assert_eq!(named_limit(summary), name, "{summary}");
            assert_eq!(name.is_some_and(model_limit), model, "{summary}");
        }
        // Also while the summary still says when the limit resets.
        for (summary, account_wide) in [
            ("Claude weekly limit reached · resets 3pm", true),
            ("Codex usage limit reached · resets 3pm", true),
            ("Claude Opus limit reached · resets 3pm", false),
            ("Claude isn't signed in", false),
        ] {
            assert_eq!(account_wide_limit(summary), account_wide, "{summary}");
        }
    }

    #[test]
    fn distinct_or_unproved_incidents_and_unrelated_http_failures_stay_distinct() {
        let a = Failure::parse(Provider::Claude, "quota exceeded: account A").unwrap();
        let b = Failure::parse(Provider::Claude, "quota exceeded: account B").unwrap();
        assert_ne!(a.key, b.key);
        assert!(matches!(a.key, Cow::Borrowed(_)));
        assert!(Failure::parse(Provider::Claude, "tool endpoint returned HTTP 401").is_none());
        assert!(Failure::parse(Provider::Claude, "tool returned HTTP 429").is_none());
        assert!(Failure::parse(Provider::Claude, "Something else failed").is_none());
        assert!(
            Failure::parse(
                Provider::Claude,
                "You've hit your limit; resets whenever available"
            )
            .unwrap()
            .reset
            .is_none()
        );
    }

    #[test]
    fn adjacent_failures_keep_conservative_classification_and_bounded_display() {
        for (raw, kind) in [
            (
                "authentication_error: invalid credentials",
                FailureKind::Authentication,
            ),
            ("overloaded_error", FailureKind::Capacity),
            ("connection reset by peer", FailureKind::Connection),
            ("request was interrupted", FailureKind::Interrupted),
        ] {
            let failure = Failure::parse(Provider::Claude, raw).unwrap();
            assert_eq!(failure.kind, kind);
            assert_eq!(failure.details, raw);
            assert_eq!(failure.key, raw);
            assert!(failure.summary.len() < 256);
        }
        let raw = format!(
            "You've hit your limit · resets {}\n{}",
            "1".repeat(500),
            "diagnostic".repeat(100_000)
        );
        let failure = Failure::parse(Provider::Claude, &raw).unwrap();
        assert!(failure.reset.is_none());
        assert_eq!(failure.details.len(), raw.len());
        assert!(failure.summary.len() < 256);
    }

    #[test]
    fn a_provider_that_reaches_no_network_reads_as_a_lost_connection() {
        for (provider, raw) in [
            (Provider::Claude, "API Error: Unable to connect to API"),
            (
                Provider::Claude,
                "API Error: Unable to connect to API (ConnectionRefused)",
            ),
            (
                Provider::Claude,
                "Unable to connect to API. Check your internet connection",
            ),
            (Provider::Claude, "API Error: Connection error."),
            (Provider::Claude, "API Error: Request timed out."),
            (
                Provider::Codex,
                "stream disconnected before completion: error sending request for url (https://example.com/responses)",
            ),
            (
                Provider::Codex,
                "stream disconnected before completion: stream closed before response.completed",
            ),
        ] {
            let failure = Failure::parse(provider, raw).expect(raw);
            assert_eq!(failure.kind, FailureKind::Connection, "{raw}");
        }
        // Trying again gets past no certificate.
        assert!(
            Failure::parse(
                Provider::Claude,
                "API Error: Unable to connect to API: SSL certificate has been revoked",
            )
            .is_none()
        );
        // Another program's words about another host.
        assert!(
            Failure::parse(Provider::Claude, "gh: unable to connect to api.example.com",).is_none()
        );
    }

    #[test]
    fn structured_request_diagnostics_cannot_inject_failure_kind_or_reset() {
        for diagnostic in [
            "quota exceeded · resets 9:30pm",
            "authentication_error: please sign in again",
            "overloaded_error",
            "request was interrupted",
        ] {
            let raw = serde_json::json!({
                "type": "connection_error",
                "message": "Connection reset by peer",
                "request": {"prompt": diagnostic},
                "model": diagnostic,
                "error": diagnostic,
                "diagnostics": {"message": diagnostic, "type": "rate_limit_error"}
            })
            .to_string();
            let failure = Failure::parse(Provider::Claude, &raw).unwrap();
            assert_eq!(failure.kind, FailureKind::Connection);
            assert!(failure.reset.is_none());
            assert_eq!(failure.key, raw);
            assert_eq!(failure.details, raw);
            assert_eq!(failure.details.as_ptr(), raw.as_ptr());

            let unknown = serde_json::json!({
                "type": "invalid_request_error",
                "message": "The requested model does not exist",
                "request": {"prompt": diagnostic},
                "model": diagnostic
            })
            .to_string();
            assert!(Failure::parse(Provider::Codex, &unknown).is_none());
        }
        for raw in [
            r#"{"type":"connection_error","message":"Connection reset by peer","error":{"type":"rate_limit_error","message":"quota exceeded · resets 9:30pm"}}"#,
            r#"{"type":"api_error","message":"Connection reset by peer","error":"quoted quota exceeded"}"#,
            r#"{"message":"Connection reset by peer","error":{"message":"quota exceeded"}}"#,
        ] {
            let failure = Failure::parse(Provider::Claude, raw).unwrap();
            assert_eq!(failure.kind, FailureKind::Connection);
            assert!(failure.reset.is_none());
            assert_eq!(failure.details, raw);
        }
        // An explicit type remains authoritative even if its actual message
        // quotes a different failure; this is not a provider account limit.
        let raw = r#"{"type":"connection_error","message":"Remote diagnostic quoted quota exceeded · resets 9:30pm"}"#;
        let failure = Failure::parse(Provider::Claude, raw).unwrap();
        assert_eq!(failure.kind, FailureKind::Connection);
        assert!(failure.reset.is_none());
        assert_eq!(failure.details, raw);
        let raw = r#"{"type":"rate_limit_error","message":"Quota exceeded","request":{"prompt":"resets 9:30pm"}}"#;
        let failure = Failure::parse(Provider::Claude, raw).unwrap();
        assert_eq!(failure.kind, FailureKind::AccountLimit);
        assert!(failure.reset.is_none());
        assert_eq!(failure.key, raw);
    }

    #[test]
    fn a_request_the_service_turned_down_is_no_lost_connection() {
        let codex = "Codex's service refused to answer";
        let claude = "Claude's service refused to answer";
        let flagged = "This request has been flagged for possible cybersecurity risk.";
        let biology = "This request has been flagged for possible biological risk.";
        let safety = "Your request was blocked by our safety systems.";
        let bare_with_mode =
            format!("stream disconnected before completion: Request blocked.\n{FORK_WITH_LESS}");
        let flagged_with_mode = format!("{flagged}\n{FORK_WITH_LESS}");
        let exited_blocked =
            format!("{PROVIDER_EXITED}exit status: 1{PRINTED_ERRORS}{flagged}\ntraceback footer");
        for (provider, said, summary, reason) in [
            (
                Provider::Codex,
                "stream disconnected before completion: Request blocked.",
                codex,
                None,
            ),
            (Provider::Codex, flagged, codex, Some(flagged)),
            (Provider::Codex, biology, codex, Some(biology)),
            (
                Provider::Claude,
                "API Error: 400 Your request was blocked.",
                claude,
                None,
            ),
            (
                Provider::Claude,
                "API Error: 400 Your request was blocked by our safety systems.",
                claude,
                Some(safety),
            ),
            (
                Provider::Claude,
                r#"API Error: 400 {"type":"error","error":{"type":"invalid_request_error","message":"Your request was blocked by our safety systems."}}"#,
                claude,
                Some(safety),
            ),
            (Provider::Codex, bare_with_mode.as_str(), codex, None),
            (
                Provider::Claude,
                "API Error: 400 Your request was blocked.\n\nRequest ID: req_123",
                claude,
                None,
            ),
            (
                Provider::Codex,
                flagged_with_mode.as_str(),
                codex,
                Some(flagged),
            ),
            (
                Provider::Codex,
                exited_blocked.as_str(),
                codex,
                Some(flagged),
            ),
        ] {
            let failure = Failure::parse(provider, said).unwrap();
            assert_eq!(failure.kind, FailureKind::Blocked);
            assert_eq!(failure.summary, summary);
            assert_eq!(failure.reason.as_deref(), reason, "{said}");
        }
        let lost = "stream disconnected before completion: stream closed before response.completed";
        let failure = Failure::parse(Provider::Codex, lost).unwrap();
        assert_eq!(failure.kind, FailureKind::Connection);
    }

    #[test]
    fn structured_provider_error_envelopes_keep_genuine_actions_and_original_details() {
        for (error, kind, reset) in [
            (
                serde_json::json!({"type":"rate_limit_error", "message":"You've hit your limit · resets 1:30pm (America/Los_Angeles)"}),
                FailureKind::AccountLimit,
                Some("1:30pm (America/Los_Angeles)"),
            ),
            (
                serde_json::json!({"type":"authentication_error", "message":"Credentials were rejected"}),
                FailureKind::Authentication,
                None,
            ),
            (
                serde_json::json!({"type":"overloaded_error", "message":"Please try later"}),
                FailureKind::Capacity,
                None,
            ),
            (
                serde_json::json!({"type":"connection_error", "message":"Socket closed"}),
                FailureKind::Connection,
                None,
            ),
            (
                serde_json::json!({"type":"interrupted_error", "message":"Stopped"}),
                FailureKind::Interrupted,
                None,
            ),
            (
                serde_json::json!({"type":"api_error", "message":"Provider is at capacity"}),
                FailureKind::Capacity,
                None,
            ),
            (
                serde_json::json!({"type":"invalid_request_error", "code":"insufficient_quota", "message":"Quota exceeded · resets at 2:30pm"}),
                FailureKind::AccountLimit,
                Some("2:30pm"),
            ),
        ] {
            let direct = error.to_string();
            let nested = serde_json::json!({
                "type":"error", "message":"Outer diagnostic quoted authentication_error", "error":error,
                "request":{"prompt":"authentication_error · resets 9:30pm"}
            })
            .to_string();
            for raw in [direct, nested.clone(), format!("API Error: 429 {nested}")] {
                let failure = Failure::parse(Provider::Claude, &raw).unwrap();
                assert_eq!(failure.kind, kind);
                assert_eq!(failure.reset.as_deref(), reset);
                assert_eq!(failure.details, raw);
                assert_eq!(failure.details.as_ptr(), raw.as_ptr());
                // A provider at capacity gives no time, so none is made up.
                assert_eq!(failure.action.is_empty(), kind == FailureKind::Capacity);
                if let Some(reset) = reset {
                    let plain = format!("You've hit your limit · resets {reset}");
                    assert_eq!(
                        failure.key,
                        Failure::parse(Provider::Claude, &plain).unwrap().key
                    );
                } else {
                    assert_eq!(failure.key, raw);
                }
            }
        }
        // Some adapters extract a message rather than preserving the object;
        // both that text and an error string envelope retain phrase semantics.
        for raw in [
            r#"{"message":"Access token could not be refreshed","request":{"prompt":"quota exceeded"}}"#,
            r#"{"error":"Access token could not be refreshed","request":{"prompt":"quota exceeded"}}"#,
        ] {
            assert_eq!(
                Failure::parse(Provider::Codex, raw).unwrap().kind,
                FailureKind::Authentication
            );
        }
        let type_only = r#"{"type":"rate_limit_error","request":{"prompt":"resets 9:30pm"}}"#;
        let failure = Failure::parse(Provider::Claude, type_only).unwrap();
        assert_eq!(failure.kind, FailureKind::AccountLimit);
        assert!(failure.reset.is_none());
    }

    #[test]
    fn an_antigravity_sign_in_failure_says_whether_the_keyring_is_to_blame() {
        let failure = |version| {
            format!(
                "{}: {} (Authentication required)",
                crate::chat::ACP_SIGN_IN_PREFIX,
                crate::agent::antigravity::chat_sign_in_advice(version)
            )
        };
        // An Antigravity that can keep its sign-in in a file needs one made
        // from cagents, whatever the keyring holds.
        let current = failure(Some("1.5.18"));
        let parsed = Failure::parse(Provider::Antigravity, &current).unwrap();
        assert_eq!(parsed.kind, FailureKind::Authentication);
        assert_eq!(parsed.summary, "Antigravity sign-in needs attention");
        assert!(
            parsed
                .action
                .starts_with("Sign in to Antigravity again from cagents.")
        );
        assert!(parsed.action.contains("not the desktop keyring"));
        // One too old for that reads it from the keyring, which a headless
        // boot leaves locked: signing in again alone would not last.
        let outdated = failure(Some("1.5.15"));
        let parsed = Failure::parse(Provider::Antigravity, &outdated).unwrap();
        assert_eq!(parsed.kind, FailureKind::Authentication);
        assert_eq!(parsed.summary, "Antigravity needs an update to sign in");
        assert!(
            parsed
                .action
                .starts_with("Update Antigravity by running agy update")
        );
        // Another ACP agent's sign-in keeps the general advice.
        let muse = format!(
            "{}: sign in to Muse, then try again. (Authentication required)",
            crate::chat::ACP_SIGN_IN_PREFIX
        );
        let parsed = Failure::parse(Provider::Muse, &muse).unwrap();
        assert_eq!(
            parsed.action,
            "Check the selected account and sign in again."
        );
    }

    #[test]
    fn malformed_or_unproved_structured_diagnostics_do_not_gain_provider_authority() {
        for raw in [
            r#"{"request":{"prompt":"quota exceeded"}}"#,
            r#"{"model":"authentication_error","diagnostics":{"message":"quota exceeded"}}"#,
            r#"{"type":"error","error":{"request":{"prompt":"quota exceeded"}}}"#,
            r#"[{"prompt":"quota exceeded"}]"#,
            r#"{"type":"rate_limit_error","message":"quota exceeded""#,
            r#"API Error: 429 {"request":{"prompt":"quota exceeded"}}"#,
            r#"API Error: 401 {"error":{"type":"unknown","message":"Tool endpoint returned HTTP 401"}}"#,
        ] {
            assert!(Failure::parse(Provider::Claude, raw).is_none(), "{raw}");
        }
        // Preserve the existing bounded work policy for oversized structures;
        // an incomplete prefix is unknown, not prose authority for a reset.
        let raw = serde_json::json!({
            "type":"connection_error", "message":"Connection reset by peer",
            "request":{"prompt":format!("quota exceeded {}", "x".repeat(20_000))}
        })
        .to_string();
        assert!(Failure::parse(Provider::Claude, &raw).is_none());
    }

    #[test]
    fn a_listed_failure_reads_as_one_line_never_a_raw_payload() {
        let limit = summary(Provider::Codex, "Usage limit reached for this plan");
        assert!(limit.starts_with("Codex usage limit reached"), "{limit}");
        // A limit keeps the time it can be used again.
        let own = "You\u{2019}ve hit your usage limit. Try again at Nov 8th, 2026 11:11 AM.";
        assert_eq!(
            summary(Provider::Codex, own),
            "Codex usage limit reached · resets Nov 8th, 2026 11:11 AM"
        );
        assert_eq!(
            summary(
                Provider::Claude,
                "[ede_diagnostic] result_type=user stop_reason=tool_use"
            ),
            "Request failed"
        );
        assert_eq!(
            summary(Provider::Claude, "\nThe process exited\nwith details"),
            "The process exited"
        );
    }

    #[test]
    fn runtime_exit_reports_explain_the_stop_in_plain_words() {
        let oom = format!(
            "{PROVIDER_OUT_OF_MEMORY} systemd-oomd ended it and the commands it was running. Provider exited with signal: 9 (SIGKILL)"
        );
        let failure = Failure::parse(Provider::Claude, &oom).unwrap();
        assert_eq!(failure.kind, FailureKind::OutOfMemory);
        assert!(
            failure.summary.contains("ran out of memory"),
            "{}",
            failure.summary
        );
        assert!(
            failure.action.contains("send a message"),
            "{}",
            failure.action
        );
        assert_eq!(
            failure.summary,
            "Claude Code stopped because the computer ran out of memory"
        );
        assert_eq!(failure.details, oom);

        let command = format!(
            "{COMMAND_OUT_OF_MEMORY} systemd-oomd ended it (12 processes); the agent is still running."
        );
        let failure = Failure::parse(Provider::Codex, &command).unwrap();
        assert_eq!(failure.kind, FailureKind::CommandOutOfMemory);
        // The stopped command's step reads "failed"; the card agrees.
        assert_eq!(
            failure.summary,
            "A command failed because the computer ran out of memory"
        );
        // The agent carries on, and the notice outlives its work: no
        // claim that it is still working.
        assert_eq!(failure.action, "The agent was told the command failed.");
        // An agent kept running across an update reports in the words an
        // earlier build used, which read the same.
        for (legacy, kind) in [
            (
                "The system ran out of memory, so the agent was stopped. systemd-oomd ended it. Provider exited with signal: 9 (SIGKILL)",
                FailureKind::OutOfMemory,
            ),
            (
                "The system ran out of memory, so a command the agent started was stopped. systemd-oomd ended it; the agent is still running.",
                FailureKind::CommandOutOfMemory,
            ),
        ] {
            assert_eq!(
                Failure::parse(Provider::Claude, legacy).map(|failure| failure.kind),
                Some(kind)
            );
            assert_eq!(is_notice(legacy), kind == FailureKind::CommandOutOfMemory);
        }

        for (raw, summary) in [
            (
                "Provider exited with signal: 9 (SIGKILL)",
                "Claude Code was force-stopped",
            ),
            (
                "Provider exited with signal: 6 (SIGABRT) (core dumped)",
                "Claude Code crashed",
            ),
            (
                "Provider exited with signal: 15 (SIGTERM)",
                "Claude Code was stopped",
            ),
            (
                "Provider exited with signal: 40",
                "Claude Code stopped unexpectedly",
            ),
            (
                "Provider exited with exit status: 3. Last ignored output: boom",
                "Claude Code quit unexpectedly with code 3",
            ),
        ] {
            let failure = Failure::parse(Provider::Claude, raw).unwrap();
            assert_eq!(failure.kind, FailureKind::Exited, "{raw}");
            assert_eq!(failure.summary, summary, "{raw}");
            assert!(!failure.action.contains("Resume"), "{raw}");
            assert_eq!(failure.details, raw);
        }
    }

    #[test]
    fn an_exit_says_what_the_agent_printed_last() {
        let summary = |status: &str, printed: &str| {
            let report = format!("{PROVIDER_EXITED}{status}{PRINTED_ERRORS}{printed}");
            let failure = Failure::parse(Provider::Codex, &report).unwrap();
            assert_eq!(failure.kind, FailureKind::Exited, "{report}");
            assert_eq!(failure.details, report);
            assert!(!failure.summary.contains('\n'));
            failure.summary
        };
        for (printed, reason) in [
            (
                "Error: config.toml is invalid.",
                "Error: config.toml is invalid",
            ),
            // An error outranks what is printed after it.
            (
                "error: no such model\nshutting down",
                "error: no such model",
            ),
            ("going down", "going down"),
            // As a build before the output was cleaned recorded it.
            (
                "\u{1b}[31m2026-01-02T03:04:05.678Z ERROR\u{1b}[0m codex_core: disk is full\n2026-01-02T03:04:06Z  INFO codex: error count 1",
                "codex_core: disk is full",
            ),
            (
                "thread 'main' panicked at src/main.rs:1:2:\nindex out of bounds\nnote: run with `RUST_BACKTRACE=1`",
                "index out of bounds",
            ),
            (
                "Error: spawn ENOENT\n    at Process.onexit (node:internal/child_process:1:2)\n\nNode.js v22.1.0",
                "Error: spawn ENOENT",
            ),
            (
                "thread 'main' panicked at src/main.rs:1:2:\nindex out of bounds\nstack backtrace:\n   1: core::panicking::panic_fmt\n   2: core::panic::location\nnote: Some details are omitted",
                "index out of bounds",
            ),
            // A full Rust backtrace past the tail window must not crowd out the panic.
            (
                "thread 'main' panicked at src/main.rs:1:2:\nindex out of bounds\nstack backtrace:\n   0: std::panicking::begin_panic_handler\n             at /rustc/abc/library/std/src/panicking.rs:665:5\n   1: core::panicking::panic_fmt\n   2: core::panicking::panic_bounds_check\n   3: app::run\n   4: app::serve\n   5: app::main\n   6: std::rt::lang_start\n   7: main\n   8: __libc_start_main\n   9: _start\nnote: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.",
                "index out of bounds",
            ),
            (
                "Error: failed to read config\n\nStack backtrace:\n   0: anyhow::error::from\n   1: a\n   2: b\n   3: c\n   4: d\n   5: e\n   6: f\n   7: g\n   8: h\n   9: _start",
                "Error: failed to read config",
            ),
            (
                "thread 'main' panicked at src/main.rs:1:2:\nfirst panic\nstack backtrace:\n   0: foo::bar\n   1: _start\nfatal runtime error: aborting",
                "fatal runtime error: aborting",
            ),
            // Claude Code's runtime closes with its own version.
            ("it can't go on\n\nBun v1.5.0 (Linux x64)", "it can't go on"),
            ("it can't go on\n\nDeno v2.1.4", "it can't go on"),
            ("it can't go on\n\nDeno 2.1.4", "it can't go on"),
            ("Deno 2.1.4 failed to start", "Deno 2.1.4 failed to start"),
            (
                "it can't go on\n\nhttps://bun.report/1.5.0/example",
                "it can't go on",
            ),
            (
                "https://example.invalid returned 500",
                "https://example.invalid returned 500",
            ),
            (
                "Bun v1.5.0 (6a65ecb61) Linux x64\npanic(main thread): Segmentation fault at address 0x0\noh no: Bun has crashed\n\nTo send a redacted crash report:\n   https://bun.report/1.5.0/example",
                "panic(main thread): Segmentation fault at address 0x0",
            ),
        ] {
            assert_eq!(
                summary("exit status: 3", printed),
                format!("Codex quit unexpectedly with code 3: {reason}")
            );
        }
        assert_eq!(
            summary(
                "signal: 6 (SIGABRT) (core dumped)",
                "fatal runtime error: stack overflow"
            ),
            "Codex crashed: fatal runtime error: stack overflow"
        );
        // Nothing it printed explains being stopped from outside, and what
        // did isn't guessed.
        for (signal, summarized) in [
            ("signal: 9 (SIGKILL)", "Codex was force-stopped"),
            ("signal: 15 (SIGTERM)", "Codex was stopped"),
        ] {
            assert_eq!(summary(signal, "ERROR you are not logged in"), summarized);
        }
        assert_eq!(
            summary("exit status: 1", "2026-01-02T03:04:06Z WARN codex: slow"),
            "Codex quit unexpectedly with code 1"
        );
        let long = summary("exit status: 1", &"\u{e9}".repeat(20_000));
        assert!(long.ends_with('\u{2026}') && long.chars().count() < 220);
        assert!(
            !connection_cause(
                Provider::Codex,
                &format!(
                    "{PROVIDER_EXITED}exit status: 1{PRINTED_ERRORS}{}",
                    "x".repeat(900)
                )
            )
            .ends_with('.')
        );
    }

    #[test]
    fn an_agent_that_refuses_an_argument_may_need_an_update() {
        for (printed, dated) in [
            ("error: unknown option '--thinking-display'", true),
            (
                "error: unexpected argument '--listen' found\n\nUsage: codex [OPTIONS]",
                true,
            ),
            ("error: unrecognized subcommand 'app-server'", true),
            ("error: no such model", false),
        ] {
            let report = format!("{PROVIDER_EXITED}exit status: 2{PRINTED_ERRORS}{printed}");
            let failure = Failure::parse(Provider::Codex, &report).unwrap();
            assert_eq!(failure.kind, FailureKind::Exited, "{report}");
            assert_eq!(failure.action.contains("Update it"), dated, "{report}");
            assert!(dated || failure.action.is_empty(), "{report}");
        }
    }

    /// What the connection said as the agent ended isn't why it ended, and
    /// neither is an error the agent carried on after.
    #[test]
    fn an_exit_is_not_mistaken_for_an_earlier_or_lesser_failure() {
        let reset = "Codex WebSocket read: IO error: Connection reset by peer (os error 104)";
        let report = format!("{PROVIDER_EXITED}signal: 9 (SIGKILL)\n{reset}");
        let failure = Failure::parse(Provider::Codex, &report).unwrap();
        assert_eq!(failure.kind, FailureKind::Exited);
        assert_eq!(failure.summary, "Codex was force-stopped");
        let earlier = format!(
            "{PROVIDER_EXITED}exit status: 1{PRINTED_ERRORS}ERROR quota exceeded\n{}",
            "carrying on\n".repeat(20)
        );
        assert_eq!(
            Failure::parse(Provider::Codex, &earlier).unwrap().kind,
            FailureKind::Exited
        );
        let last =
            format!("{PROVIDER_EXITED}exit status: 1\n{reset}{PRINTED_ERRORS}ERROR Not logged in");
        assert_eq!(
            Failure::parse(Provider::Codex, &last).unwrap().kind,
            FailureKind::Authentication
        );
    }

    #[test]
    fn a_lost_connection_says_what_to_do_rather_than_how_it_failed() {
        let report = format!(
            "{CONNECTION_LOST}\nCodex WebSocket read: IO error: Connection reset by peer (os error 104)"
        );
        assert!(Failure::parse(Provider::Codex, &report).is_none());
        for said in [
            headline(&report),
            summary(Provider::Codex, &report),
            connection_cause(Provider::Codex, &report),
        ] {
            assert_eq!(said, CONNECTION_LOST);
        }
    }

    #[test]
    fn an_exit_whose_output_names_its_cause_keeps_that_cause() {
        let limit = "Provider exited with exit status: 1. Last ignored output: You've hit your limit · resets 3pm";
        assert_eq!(
            Failure::parse(Provider::Claude, limit).unwrap().kind,
            FailureKind::AccountLimit
        );
        let auth = "Provider exited with exit status: 1. Last ignored output: Invalid API key · Please run /login";
        assert_eq!(
            Failure::parse(Provider::Claude, auth).unwrap().kind,
            FailureKind::Authentication
        );
    }

    #[test]
    fn provider_prose_mentioning_an_exit_is_not_a_runtime_report() {
        // Only a report that leads with the runtime's own wording is one;
        // the same words quoted later by a provider keep their own class.
        let quoted = "Tool endpoint said: Provider exited with signal: 9 (SIGKILL)";
        assert!(
            Failure::parse(Provider::Claude, quoted)
                .is_none_or(|failure| failure.kind != FailureKind::Exited)
        );
    }

    /// Every way the retained actor's transport reports a request it could
    /// not finish reads as an agent that didn't respond, in plain words with
    /// a next step, and keeps the report itself, with the request it names,
    /// for Details. Only a report that leads with it is one.
    #[test]
    fn retained_actor_transport_reports_read_as_an_unresponsive_agent() {
        use actor_transport::*;
        for (report, summary) in [
            (DEADLINE, "Claude Code didn't respond in time"),
            (INSPECT_DEADLINE, "Claude Code didn't respond in time"),
            (
                DESCRIPTOR_CLOSED,
                "Claude Code stopped responding partway through",
            ),
            (
                STOPPED_ACCEPTING,
                "Claude Code stopped responding partway through",
            ),
            (
                ENDED_EARLY,
                "Claude Code stopped responding partway through",
            ),
        ] {
            for raw in [
                report.to_owned(),
                format!("{report} during the `presentation_binary` request"),
            ] {
                let failure = Failure::parse(Provider::Claude, &raw).unwrap();
                assert_eq!(failure.kind, FailureKind::Unresponsive, "{raw}");
                assert_eq!(failure.summary, summary, "{raw}");
                assert!(failure.action.contains("clears once it answers"), "{raw}");
                assert!(!failure.summary.contains("Retained"), "{raw}");
                assert_eq!(failure.details, raw);
                assert_eq!(super::summary(Provider::Claude, &raw), summary);
            }
            let quoted = format!("The agent wrote: {report}");
            assert!(
                Failure::parse(Provider::Claude, &quoted)
                    .is_none_or(|failure| failure.kind != FailureKind::Unresponsive),
                "{quoted}"
            );
        }
    }

    #[test]
    fn a_headline_says_what_an_api_error_says() {
        let flagged = "API Error: Opus 5.5's safeguards flagged this session \
            (https://policy.example.test/usage). You may be seeing this for the first time.\n\n\
            Request ID: req_fixture";
        assert_eq!(
            headline(flagged),
            "Opus 5.5's safeguards flagged this session."
        );
        // The adapter's report reads as what it repeats.
        let report = claude_error_report("invalid_request", flagged);
        assert_eq!(
            headline(&report),
            "Opus 5.5's safeguards flagged this session."
        );
        assert_eq!(reported_text(&report), flagged);
        assert_eq!(
            claude_error_parts(&report),
            Some(("invalid_request", flagged))
        );
        // Prose that opens like a report is not one.
        assert_eq!(claude_error_parts("Claude: Its provider stopped."), None);
        assert_eq!(
            reported_text("Claude: invalid_request"),
            "Claude: invalid_request"
        );
        // A structured body says its message; a status or a request says
        // nothing a reader can use.
        assert_eq!(
            headline(
                r#"API Error: 500 {"type":"error","error":{"type":"api_error","message":"Internal server error. Retry later."}}"#
            ),
            "Internal server error."
        );
        assert_eq!(headline("API Error: 529 Overloaded"), "Overloaded");
        // Only a number standing alone is a status.
        assert_eq!(
            headline("API Error: 1M context is unavailable"),
            "1M context is unavailable"
        );
        assert_eq!(headline("API Error: 429\nrequest-id: x"), "Request failed");
        assert_eq!(headline(r#"{"request":"A"}"#), "Request failed");
        // A parenthesis with words, or a link among words, stays.
        assert_eq!(
            headline("API Error: Model busy (try later). More text"),
            "Model busy (try later)."
        );
        // Other failures keep their first line.
        assert_eq!(
            headline("\nGit failed. See log\nmore"),
            "Git failed. See log"
        );
    }

    #[test]
    fn the_report_of_an_error_and_its_item_share_an_identity() {
        let limit = "You've hit your weekly limit\nAPI Error: 429";
        let item = Failure::parse(Provider::Claude, limit).unwrap();
        let report = claude_error_report("rate_limit", limit);
        let reported = Failure::parse(Provider::Claude, &report).unwrap();
        assert_eq!(item.key, reported.key);
        assert_eq!(item.kind, reported.kind);
        // A request the report quotes is not its cause, as for the item.
        let quoted = r#"API Error: 400 {"error":{"type":"invalid_request_error","message":"Bad request"},"request":{"prompt":"quota exceeded"}}"#;
        assert!(Failure::parse(Provider::Claude, quoted).is_none());
        assert!(
            Failure::parse(
                Provider::Claude,
                &claude_error_report("invalid_request", quoted)
            )
            .is_none()
        );
        // The code says what words that name no cause leave open.
        let neutral = "API Error: Request rejected · temporary issue";
        assert!(Failure::parse(Provider::Claude, neutral).is_none());
        let limited = claude_error_report("rate_limit", neutral);
        let limited = Failure::parse(Provider::Claude, &limited).unwrap();
        assert_eq!(limited.kind, FailureKind::AccountLimit);
        assert_eq!(limited.key, neutral);
        let truncated = claude_error_report("rate_limit", r#"API Error: 429 {"error":"#);
        assert_eq!(
            Failure::parse(Provider::Claude, &truncated).map(|failure| failure.kind),
            Some(FailureKind::AccountLimit)
        );
    }

    #[test]
    fn a_codex_code_decides_only_what_the_words_leave_open() {
        for (code, words, kind) in [
            (
                CodexErrorCode::UsageLimit,
                "Your workspace is out of credits. Add credits to continue.",
                FailureKind::AccountLimit,
            ),
            (
                CodexErrorCode::Overloaded,
                "Flex capacity unavailable.",
                FailureKind::Capacity,
            ),
            (
                CodexErrorCode::Unauthorized,
                "Your session has ended.",
                FailureKind::Authentication,
            ),
        ] {
            assert!(Failure::parse(Provider::Codex, words).is_none(), "{words}");
            let report = codex_error_report(code, words.into());
            let failure = Failure::parse(Provider::Codex, &report).unwrap();
            assert_eq!(failure.kind, kind);
            assert_eq!(failure.reason.as_deref(), Some(words));
            assert_eq!(failure.key, words);
            assert_eq!(reported_text(&report), words);
            assert_eq!(headline(&report), headline(words));
            assert_eq!(
                super::super::requires_sign_in(Provider::Codex, &report),
                code == CodexErrorCode::Unauthorized
            );
            // Only Codex's adapter writes these.
            assert!(Failure::parse(Provider::Claude, &report).is_none());
        }
        // Clear words stand, whatever the code.
        for words in [
            "Selected model is at capacity. Please try a different model.",
            "You've hit your usage limit. Try again later.",
            "",
        ] {
            assert_eq!(
                codex_error_report(CodexErrorCode::Unauthorized, words.into()),
                words
            );
        }
        // Prose that opens the same way is no report.
        assert_eq!(
            reported_text("Codex: something\nelse"),
            "Codex: something\nelse"
        );
    }

    #[test]
    fn omp_quota_and_token_failures_classify_without_claiming_managed_sign_in() {
        for raw in ["API quota exhausted", "quota exhausted for this project"] {
            let failure = Failure::parse(Provider::Omp, raw).expect(raw);
            assert_eq!(failure.kind, FailureKind::AccountLimit, "{raw}");
            assert_eq!(failure.summary, "Oh My Pi usage limit reached", "{raw}");
        }
        for raw in [
            "Your access token could not be refreshed",
            "Refresh token has expired",
            "Refresh token is expired",
            "Refresh token has been revoked",
            "Refresh token has already been used",
            "OAuth token expired",
        ] {
            let failure = Failure::parse(Provider::Omp, raw).expect(raw);
            assert_eq!(failure.kind, FailureKind::Authentication, "{raw}");
            assert_eq!(failure.summary, "Oh My Pi sign-in needs attention", "{raw}");
            assert!(!super::super::requires_sign_in(Provider::Omp, raw), "{raw}");
        }
        assert!(!super::super::requires_sign_in(
            Provider::Omp,
            "Not logged in"
        ));
    }
}
