use super::*;
use crate::model::ChannelId;
use crate::update::{UpdateJob, UpdatePhase, UpdateState};
use cagents_ui_settings::UpdateSummary;
use cosmic::iced::futures::SinkExt;
use std::collections::BTreeMap;

mod notice;

/// What started an update check.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum CheckOrigin {
    /// The startup or six-hourly check, whose failures space out the next.
    #[default]
    Background,
    /// About coming into view. Its failure shows there, and leaves the
    /// background check's backoff to the background check.
    About,
    /// The person pressed a button.
    Person,
}

#[derive(Default)]
pub(super) struct State {
    result: Option<UpdateState>,
    job: Option<UpdateJob>,
    error: Option<String>,
    checking: bool,
    applying: bool,
    polling: bool,
    poll_again: bool,
    poll_retry: bool,
    listening_for_progress: Option<String>,
    review_deferred: bool,
    /// Whether this window runs from an installation tree, the only place an
    /// install can leave it behind.
    watch_installation: bool,
    discovery_watch: usize,
    discovery_watch_failed: bool,
    #[cfg(feature = "development")]
    watch_review_fixture: bool,
    inspecting: bool,
    /// The installed UI executable this window has been left behind by.
    superseded: Option<PathBuf>,
    restarting: bool,
    pub(super) confirmation: Option<crate::update::UpdateConfirmation>,
    submitted_confirmation: Option<String>,
    /// The conversations a confirmed update holds new turns in, by job.
    /// Kept here because the job gives its confirmation up once it has
    /// prepared the windows, while they are still closing.
    held_turns: Option<(String, HashSet<crate::model::TerminalId>)>,
    /// The waiting chip's label and its shaped width, measured as the wait
    /// changes rather than on every layout of the tab strip.
    waiting_chip: Option<(String, f32)>,
    /// The job whose review was set aside to go and deal with a session that
    /// blocks it. Its dialog stays away until nothing blocks any more, or
    /// until the update control asks for it again.
    set_aside: Option<String>,
    /// When a check last reached the release server.
    last_checked: Option<std::time::SystemTime>,
    /// When the last check started, whether or not it reached the server.
    last_attempt: Option<std::time::Instant>,
    /// Background checks that failed in a row, which spaces out the next.
    check_failures: u32,
    /// Why the last check the user asked for, or About ran, failed. A
    /// background check's failure is only logged: a laptop that starts
    /// offline has not failed to update anything.
    check_error: Option<String>,
    /// What started the check in flight, which decides where its failure
    /// goes.
    check_origin: CheckOrigin,
    /// On-demand diagnostic records for update notices, keyed by update job ID.
    notice_records: BTreeMap<String, notice::UpdateNoticeRecord>,
}

/// How often a focused installed window looks for an install that left it
/// behind. An install that restarts the daemon shows up first as a change of
/// the daemon's health, which inspects at once, so this mostly bounds how
/// long a quieter switch of `current` goes unnoticed while someone is using
/// the window. An unfocused window inspects when it is focused again instead.
const INSTALLATION_INTERVAL: Duration = Duration::from_secs(10);

/// How long background checks wait between attempts.
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// How old the last check may be when someone opens About before it looks
/// again, so the page answers "is there an update?" without a button.
const ABOUT_STALE: Duration = Duration::from_secs(15 * 60);
/// The first retry after a failed background check; each further failure
/// doubles it, up to [`CHECK_INTERVAL`].
const FIRST_CHECK_RETRY: Duration = Duration::from_secs(2 * 60);
/// Bounded wait for refreshing the release feed when the user clicks Update.
/// Keeps offline/slow networks responsive by falling back to the cached release.
const APPLY_FEED_REFRESH_TIMEOUT: Duration = Duration::from_secs(4);
/// Cap retained diagnostic records so long-lived windows stay bounded.
const MAX_NOTICE_RECORDS: usize = 8;

fn parse_release_version(version: &str) -> Option<(u64, u64, u64)> {
    let core = version
        .trim()
        .trim_start_matches('v')
        .split(['+', '-'])
        .next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

enum ApplyFeedResolution {
    Apply(Box<crate::update::Release>),
    AlreadyCurrent {
        version: String,
    },
    UseInstaller {
        release: Box<crate::update::Release>,
        command: String,
    },
}

/// Chooses which release to apply after a quick bounded feed check on Update
/// click. Prefers any newer compatible release, recognizes when the running
/// build is already current, and falls back to `cached` on offline/slow checks.
fn resolve_apply_release(
    cached: crate::update::Release,
    refreshed: Result<UpdateState, String>,
) -> ApplyFeedResolution {
    match refreshed {
        Ok(UpdateState::Available { release: fresh }) => {
            let prefer_cached = match (
                parse_release_version(&fresh.version),
                parse_release_version(&cached.version),
            ) {
                (Some(fresh_v), Some(cached_v)) => fresh_v < cached_v,
                _ => false,
            };
            if prefer_cached {
                ApplyFeedResolution::Apply(Box::new(cached))
            } else {
                ApplyFeedResolution::Apply(fresh)
            }
        }
        Ok(UpdateState::Current { version }) => ApplyFeedResolution::AlreadyCurrent { version },
        Ok(UpdateState::InstallerAvailable { release, command }) => {
            ApplyFeedResolution::UseInstaller { release, command }
        }
        Ok(UpdateState::Unsupported { .. }) | Err(_) => {
            ApplyFeedResolution::Apply(Box::new(cached))
        }
    }
}

async fn refresh_feed_bounded(
    timeout: Duration,
    check: impl FnOnce(crate::update::CancellationToken) -> Result<UpdateState, String> + Send + 'static,
) -> Result<UpdateState, String> {
    let cancel = crate::update::CancellationToken::new();
    let worker_cancel = cancel.clone();
    let task = tokio::task::spawn_blocking(move || check(worker_cancel));
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            cancel.cancel();
            Err("release feed refresh timed out".into())
        }
    }
}

/// When the next background check is due after `failures` in a row.
fn background_check_interval(failures: u32) -> Duration {
    if failures == 0 {
        return CHECK_INTERVAL;
    }
    FIRST_CHECK_RETRY
        .saturating_mul(1 << (failures - 1).min(16))
        .min(CHECK_INTERVAL)
}

/// When `since` was, inside a sentence: `just now`, `5 min ago`,
/// `yesterday at 23:42`, `on Dec 2 at 14:05`.
fn elapsed_label(since: std::time::SystemTime, now: std::time::SystemTime) -> String {
    let (Ok(since), Ok(now)) = (
        jiff::Timestamp::try_from(since),
        jiff::Timestamp::try_from(now),
    ) else {
        return "at an unknown time".into();
    };
    crate::ui_controls::Calendar::new(now, jiff::tz::TimeZone::system())
        .recent(since)
        .in_sentence()
}

/// When the next background check runs, worded from the backoff that
/// failed checks put it on.
fn next_check_label(failures: u32) -> String {
    let interval = background_check_interval(failures);
    if interval >= CHECK_INTERVAL {
        return "Checks again every six hours.".into();
    }
    let minutes = interval.as_secs().div_ceil(60).max(1);
    let (count, unit) = if minutes < 120 {
        (minutes, "minute")
    } else {
        (minutes / 60, "hour")
    };
    format!(
        "Could not reach the release server; retrying in about {count} {unit}{}.",
        if count == 1 { "" } else { "s" }
    )
}

#[derive(Clone, Debug)]
pub enum Action {
    /// A background check, which stays quiet when it cannot reach the
    /// release server and retries with backoff.
    Check,
    /// A check the user asked for, whose outcome is always shown.
    CheckNow,
    /// The About page came into view: a background check, if the last
    /// attempt is older than [`ABOUT_STALE`].
    AboutShown,
    Checked(Result<UpdateState, String>),
    OpenReleaseNotes(String),
    /// Copies the command that installs the release the last check found.
    CopyInstallerCommand,
    Apply,
    ChoosePolicy(crate::update::impact::Policy),
    Decided {
        job: String,
        nonce: String,
        result: Result<(), String>,
    },
    ConfirmApply(String),
    ConfirmInterrupt(String),
    ConfirmParkIdle {
        nonce: String,
        items_digest: String,
    },
    ReviewJob,
    /// Leave the review to look at a session it names, keeping the update.
    ShowSession(crate::model::TerminalId),
    CopyDetails,
    ToggleNoticeDetails(String),
    CopyNoticeDetails(String),
    OpenNoticeLog(String),
    /// From About: the log of the update that failed.
    OpenUpdateLog,
    CancelApply,
    /// Apply the waiting update with the interruption impact shown in its popover.
    InterruptWaiting(String),
    /// From the waiting update's popover: give up on the update.
    CancelWaiting {
        job: String,
        nonce: String,
    },
    StartApply,
    ApplyRefreshed {
        cached: Box<crate::update::Release>,
        refreshed: Result<UpdateState, String>,
    },
    Applied(Result<Box<UpdateJob>, String>),
    ProgressWatch(String, bool),
    DiscoveryWatchFailed(usize),
    Poll,
    Polled(Option<String>, Result<Option<Box<UpdateJob>>, String>),
    InspectInstallation,
    InstallationInspected(Option<PathBuf>),
    Restart,
}

#[derive(Clone, Hash)]
enum ProgressScope {
    Installation(usize),
    Job(String),
}

fn watch_progress(scope: &ProgressScope) -> impl iced::futures::Stream<Item = Action> + use<> {
    let scope = scope.clone();
    iced::stream::channel(1, async move |mut output| {
        let active_job = matches!(scope, ProgressScope::Job(_));
        if let Ok(Ok(changes)) =
            tokio::task::spawn_blocking(move || crate::update::progress::Changes::watch(active_job))
                .await
        {
            let registered = match &scope {
                ProgressScope::Job(job) => Action::ProgressWatch(job.clone(), true),
                ProgressScope::Installation(_) => Action::Poll,
            };
            if output.send(registered).await.is_err() {
                return;
            }
            while changes.changed().await {
                if output.send(Action::Poll).await.is_err() {
                    return;
                }
            }
        }
        let failed = match scope {
            ProgressScope::Job(job) => Action::ProgressWatch(job, false),
            ProgressScope::Installation(attempt) => Action::DiscoveryWatchFailed(attempt),
        };
        let _ = output.send(failed).await;
        // Use the job's fallback or rearm passive discovery on the next focus.
        std::future::pending::<()>().await;
    })
}

/// The update review's dismissal.
fn cancel_id() -> widget::Id {
    widget::Id::new("update.cancel")
}

/// The update review's committing action.
fn confirm_id() -> widget::Id {
    widget::Id::new("update.confirm")
}

/// Opens a release's notes in the system browser.
fn release_notes_button<'a>(url: &str) -> Element<'a, Message> {
    crate::ui_controls::button::quiet("Release notes")
        .on_press(Message::UpdateUi(Action::OpenReleaseNotes(url.to_owned())))
        .into()
}

/// What the update does to the application as a whole.
fn preview_summary(preview: &crate::update::impact::Preview) -> &'static str {
    if preview.replaces_daemon {
        "The terminal service will be replaced. Your windows and tabs will reopen automatically."
    } else {
        "Your windows will reopen with the new build. The terminal service and its sessions stay running."
    }
}

fn confirmation_message<'a>(
    confirmation: &crate::update::UpdateConfirmation,
    job: Option<&'a UpdateJob>,
) -> &'a str {
    if confirmation.stop.is_some() {
        job.map_or(
            "Stopping live work needs confirmation in a terminal.",
            |job| job.message.as_str(),
        )
    } else {
        preview_summary(&confirmation.preview)
    }
}

fn confirmation_details(
    confirmation: &crate::update::UpdateConfirmation,
    job: Option<&UpdateJob>,
) -> String {
    if confirmation.stop.is_some() {
        confirmation_message(confirmation, job).to_owned()
    } else {
        let mut details = preview_details(&confirmation.preview);
        if let Some(handoff) = terminal_handoff(confirmation) {
            details.push_str(&format!("\n{handoff}\n"));
        }
        details
    }
}

/// When every blocker in `confirmation` is an idle, non-live conversation that
/// can be parked explicitly from this window, returns `(action_label, items_digest)`.
fn park_idle_offer(confirmation: &crate::update::UpdateConfirmation) -> Option<(String, String)> {
    if confirmation.stop.is_some() {
        return None;
    }
    let daemon = confirmation.preview.daemon.as_ref()?;
    let label = daemon.park_idle_action_label()?;
    let digest = daemon.parkable_idle_digest()?;
    Some((label, digest))
}

/// Why the update cannot be confirmed yet, counted so the reader knows how
/// much stands in the way before reading any of it.
fn attention_summary(daemon: &crate::update::impact::DaemonImpact) -> Option<String> {
    use crate::update::impact::Disposition;
    if daemon.parkable_idle_only() {
        let count = daemon.parkable_idle_sessions().len();
        let waits_for_active = daemon
            .sessions
            .iter()
            .any(|session| session.waits_for_work());
        let (subject, pronoun) = if count == 1 {
            ("1 idle conversation".to_owned(), "it")
        } else {
            (format!("{count} idle conversations"), "them")
        };
        let timing = if waits_for_active {
            "once active work finishes"
        } else {
            "now"
        };
        return Some(format!(
            "{subject} cannot be carried through this update. Active work and terminals aren't affected; park {pronoun} to update {timing}, or close {pronoun} first."
        ));
    }
    let sessions = daemon
        .sessions
        .iter()
        .filter(|session| session.disposition == Disposition::Blocked)
        .count();
    let subject = match (sessions, daemon.blockers.is_empty()) {
        (0, true) => return None,
        (0, false) => "The terminal service is".to_owned(),
        (1, true) => "1 session is".to_owned(),
        (count, true) => format!("{count} sessions are"),
        (1, false) => "1 session and the terminal service are".to_owned(),
        (count, false) => format!("{count} sessions and the terminal service are"),
    };
    // Waiting never clears what only a service stop resolves, which a
    // terminal reviews: say so rather than promise the update comes by itself.
    if daemon.needs_service_stop_to_install() {
        return Some(format!(
            "{subject} holding this update back, and waiting will not clear it."
        ));
    }
    // The worker observes the daemon again twice a second, so resolving
    // these is all there is to do: there is nothing to retry, and the update
    // becomes available by itself.
    Some(format!(
        "{subject} holding this update back. The update becomes available as soon as this is resolved."
    ))
}

/// Where a window's blocked review can go when waiting will not resolve it:
/// a terminal can review stopping the work that a window cannot.
fn terminal_handoff(confirmation: &crate::update::UpdateConfirmation) -> Option<String> {
    confirmation
        .terminal_command
        .as_ref()
        .filter(|_| {
            confirmation.stop.is_none()
                && !confirmable(confirmation)
                && park_idle_offer(confirmation).is_none()
        })
        .map(|command| {
            format!(
                "If this can't be resolved, cancel this review and run `{command}` from a system terminal outside cagents to review stopping that work."
            )
        })
}

/// Whether the review can be confirmed from a window. What holds an update
/// back must be resolved first: confirming anyway would save and freeze every
/// window only for the worker to refuse the stop that a terminal alone can
/// confirm. A stop list already asks for that terminal.
fn confirmable(confirmation: &crate::update::UpdateConfirmation) -> bool {
    confirmation.stop.is_none()
        && !confirmation
            .preview
            .daemon
            .as_ref()
            .is_some_and(crate::update::impact::DaemonImpact::blocked)
}

fn disposition_tone(disposition: crate::update::impact::Disposition) -> design::Tone {
    use crate::update::impact::Disposition;
    let tone: fn(&cosmic::Theme) -> iced::Color = match disposition {
        Disposition::Continues => design::success_color,
        Disposition::Resumes | Disposition::ResumePicker => design::muted_color,
        Disposition::WaitsForIdle => design::muted_color,
        Disposition::Blocked => design::warning_color,
        Disposition::Interrupted => design::destructive_color,
    };
    tone.into()
}

/// Whether confirming `preview` waits for conversations to become idle, so
/// its button says so. Only an idle-wait review waits for turns to end: under
/// interruption a conversation can still wait for a message already on its
/// way, which takes moments, and confirming updates now.
fn waits_for_idle(preview: &crate::update::impact::Preview) -> bool {
    use crate::update::impact::{Disposition, Policy};
    preview.daemon.as_ref().is_some_and(|daemon| {
        daemon.policy == Policy::WhenIdle
            && daemon
                .sessions
                .iter()
                .any(|session| session.disposition == Disposition::WaitsForIdle)
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Interruptions {
    conversations: usize,
    subagents: usize,
    delivery_waits: bool,
    terminal_input_waits: bool,
    recovery_needed: bool,
}

/// Conversations whose current turns can be interrupted. The worker can
/// interrupt these while letting any claimed deliveries finish.
fn interruptions_available(
    confirmation: &crate::update::UpdateConfirmation,
) -> Option<Interruptions> {
    use crate::update::impact::{Policy, SessionKind, WaitReason};

    if confirmation.stop.is_some() {
        return None;
    }
    let daemon = confirmation.preview.daemon.as_ref()?;
    if daemon.policy != Policy::WhenIdle || daemon.blocked() {
        return None;
    }
    let mut conversations = 0;
    let mut subagents = 0;
    let mut delivery_waits = false;
    let mut recovery_needed = false;
    for session in daemon
        .sessions
        .iter()
        .filter(|session| session.kind == SessionKind::NativeChat)
    {
        match session.wait_reason() {
            Some(WaitReason::PendingDelivery) => {
                delivery_waits = true;
                continue;
            }
            Some(WaitReason::FinishingTurn) => {}
            Some(WaitReason::TerminalInput) | None => continue,
        }
        recovery_needed |= confirmation
            .preview
            .stopped
            .iter()
            .any(|pane| pane.pane == session.id);
        conversations += 1;
        subagents += session.interrupted_subagents.len();
    }
    (conversations > 0).then_some(Interruptions {
        conversations,
        subagents,
        delivery_waits,
        terminal_input_waits: daemon
            .sessions
            .iter()
            .any(crate::update::impact::SessionImpact::settles_terminal_input),
        recovery_needed,
    })
}

fn initial_interruptions(
    confirmation: &crate::update::UpdateConfirmation,
) -> Option<Interruptions> {
    interruptions_available(confirmation)
        .filter(|impact| !impact.delivery_waits && !impact.recovery_needed)
}

fn interruption_choice_summary(impact: Interruptions) -> String {
    let Interruptions {
        conversations,
        subagents,
        delivery_waits,
        terminal_input_waits,
        recovery_needed,
    } = impact;
    let lead = if terminal_input_waits {
        "After terminal input arrives, the update interrupts"
    } else {
        "Updating now interrupts"
    };
    let mut summary = if conversations == 1 {
        format!("{lead} one running conversation")
    } else {
        format!("{lead} {conversations} running conversations")
    };
    summary.push_str(match (recovery_needed, conversations) {
        (true, _) => ". See the list for any steps to reopen conversations.",
        (false, 1) => " and then reopens it.",
        (false, _) => " and then reopens them.",
    });
    match subagents {
        0 => {}
        1 => summary.push_str(" One background agent will stop."),
        count => summary.push_str(&format!(" {count} background agents will stop.")),
    }
    if delivery_waits {
        summary.push_str(" Messages already being delivered finish before the update starts.");
    }
    summary
}

/// The conversations a confirmed update replacing the daemon stops, whose
/// new turns it holds until it is installed or given up.
fn held_turns(
    confirmation: &crate::update::UpdateConfirmation,
) -> HashSet<crate::model::TerminalId> {
    use crate::update::impact::{Disposition, SessionKind};
    if !confirmation.preview.replaces_daemon {
        return HashSet::new();
    }
    confirmation
        .preview
        .daemon
        .iter()
        .flat_map(|daemon| &daemon.sessions)
        .filter(|session| {
            session.kind == SessionKind::NativeChat && session.disposition != Disposition::Continues
        })
        .map(|session| session.id)
        .collect()
}

/// The other way to treat conversations that are mid-turn, when any are.
fn policy_choice(
    daemon: &crate::update::impact::DaemonImpact,
) -> Option<(&'static str, crate::update::impact::Policy)> {
    use crate::update::impact::{Disposition, Policy, WaitReason};
    daemon
        .sessions
        .iter()
        .any(|session| {
            session.disposition == Disposition::Interrupted
                || (session.disposition == Disposition::WaitsForIdle
                    && session.wait_reason() != Some(WaitReason::TerminalInput))
        })
        .then(|| {
            if daemon.policy == Policy::WhenIdle {
                ("Review interruption instead", Policy::Interrupt)
            } else {
                ("Wait for turns to finish instead", Policy::WhenIdle)
            }
        })
}

/// The whole preview as text, for a report or a search: a drag selects
/// within one line of the dialog, never across its rows.
fn preview_details(preview: &crate::update::impact::Preview) -> String {
    let mut details = format!(
        "Update to {}\n{}\n",
        preview.candidate.version,
        preview_summary(preview)
    );
    if let Some(daemon) = &preview.daemon {
        for session in daemon
            .sessions
            .iter()
            .map(|session| preview.session_review(session))
        {
            details.push_str(&format!(
                "\n{} — {}\n{}\n",
                session.title,
                session.label(),
                session.reason
            ));
        }
        for notice in daemon.review_notices() {
            details.push_str(&format!("\n{notice}\n"));
        }
    }
    details
}

/// The waiting update's header control and the popover it opens.
pub(super) const WAITING_CONTROL_ID: &str = "application-update";
const WAITING_CLOSE_ID: &str = "update.waiting.close";
const WAITING_CANCEL_ID: &str = "update.waiting.cancel";
pub(super) const WAITING_NOW_ID: &str = "update.waiting.now";

fn waiting_show_id(id: crate::model::TerminalId) -> String {
    format!("update.waiting.show.{id}")
}

/// An update the person confirmed that now waits for conversations to finish
/// their current work: the worker republishes who remains twice a second
/// while it waits, and each poll brings that here.
pub(super) struct IdleWait<'a> {
    pub job: &'a UpdateJob,
    pub confirmation: &'a crate::update::UpdateConfirmation,
}

/// What a waiting update says it waits for: `count` sessions, `terminals`
/// of them terminals whose input has yet to reach their programs and the
/// rest conversations finishing their work.
fn waiting_summary(count: usize, terminals: usize) -> String {
    let conversations = count - terminals;
    let finishing = match conversations {
        0 => None,
        1 if terminals == 0 => Some("this conversation finishes its current work".to_owned()),
        1 => Some("1 conversation finishes its current work".to_owned()),
        count if terminals == 0 => Some(format!(
            "these {count} conversations finish their current work"
        )),
        count => Some(format!("{count} conversations finish their current work")),
    };
    let delivered = match terminals {
        0 => None,
        1 if conversations == 0 => {
            Some("the input sent to this terminal reaches its program".to_owned())
        }
        1 => Some("the input sent to 1 terminal reaches its program".to_owned()),
        count if conversations == 0 => Some(format!(
            "the input sent to these {count} terminals reaches their programs"
        )),
        count => Some(format!(
            "the input sent to {count} terminals reaches their programs"
        )),
    };
    let until = match (finishing, delivered) {
        (None, None) => return "Nothing is left to wait for; the update is starting.".to_owned(),
        (Some(finishing), Some(delivered)) => format!("{finishing} and {delivered}"),
        (Some(only), None) | (None, Some(only)) => only,
    };
    let held = match conversations {
        0 => "",
        1 if terminals == 0 => "; new messages to it wait and are sent after the update",
        _ if terminals == 0 => "; new messages to them wait and are sent after the update",
        _ => "; new messages to the conversations wait and are sent after the update",
    };
    // Only turns can be interrupted; a wait for terminals alone may follow
    // interruptions already made.
    if conversations == 0 {
        return format!("It starts as soon as {until}.");
    }
    format!("It starts as soon as {until}. Nothing has been interrupted{held}.")
}

impl IdleWait<'_> {
    fn sessions(&self) -> impl Iterator<Item = &crate::update::impact::SessionImpact> {
        self.confirmation
            .preview
            .daemon
            .iter()
            .flat_map(|daemon| &daemon.sessions)
            .filter(|session| session.waits_for_work())
    }

    /// Each conversation still waited for, as the review names it, with why.
    fn remaining(&self) -> Vec<(crate::model::TerminalId, String, String)> {
        let preview = &self.confirmation.preview;
        let mut rows: Vec<_> = self
            .sessions()
            .map(|session| {
                let mut review = preview.session_review(session);
                let stopped = preview.stopped.iter().find(|pane| pane.pane == session.id);
                if let Some(stopped) = stopped {
                    review.reason.push(' ');
                    review.reason.push_str(&stopped.recovery_notice());
                }
                let name = preview
                    .labels
                    .names
                    .get(&session.id)
                    .cloned()
                    .unwrap_or(review.title);
                let needs_attention = stopped.is_some() || review.warns_about_agent_run;
                (needs_attention, (session.id, name, review.reason))
            })
            .collect();
        rows.sort_by_key(|(needs_attention, _)| !needs_attention);
        rows.into_iter().map(|(_, row)| row).collect()
    }

    /// How many of those waited for are terminals whose input has yet to
    /// reach their programs, rather than conversations' turns.
    fn terminals(&self) -> usize {
        self.sessions()
            .filter(|session| session.settles_terminal_input())
            .count()
    }

    /// The header's compact account, which stays readable at a glance.
    fn label(&self) -> String {
        let terminals = self.terminals();
        crate::update::impact::waiting_label(self.conversations(), terminals)
            .unwrap_or_else(|| "Update starting".into())
    }

    fn conversations(&self) -> usize {
        self.sessions()
            .filter(|session| {
                matches!(
                    session.wait_reason(),
                    Some(
                        crate::update::impact::WaitReason::FinishingTurn
                            | crate::update::impact::WaitReason::PendingDelivery
                    )
                )
            })
            .count()
    }

    /// When the worker stops waiting and gives the update up, as `14:32`.
    fn gives_up_at(&self) -> Option<String> {
        // A wait never lasts a day; a clock that says otherwise says nothing.
        let now = crate::chat::now_ms()?;
        let expires = self.confirmation.expires_at_unix_ms;
        if expires <= now || expires - now > 24 * 60 * 60 * 1000 {
            return None;
        }
        let seconds = i64::try_from(expires / 1000).ok()?;
        crate::chat::local_time(seconds).map(|time| time.clock())
    }
}

impl State {
    /// A window's update state, watching the installation it runs from if
    /// it runs from one.
    pub(super) fn new() -> Self {
        Self {
            watch_installation: crate::update::runs_from_installation(),
            #[cfg(feature = "development")]
            watch_review_fixture: crate::update::progress::Changes::has_review_fixture(),
            ..Self::default()
        }
    }

    /// What held the last update back, while the warning shown is that
    /// refusal rather than a later failure.
    fn refusal(&self) -> Option<&crate::update::impact::Refusal> {
        self.job
            .as_ref()
            .filter(|job| job.phase == UpdatePhase::Failed)
            .and_then(|job| job.refusal.as_ref())
            .filter(|refusal| self.error.as_ref() == Some(&refusal.summary()))
    }

    /// Each conversation or other work that held the last update back, one
    /// per line, for the header control's tooltip: the summary only counts
    /// them, and a window that never watched the review has no notice that
    /// names them. They are what the review found, so they are introduced
    /// as such: a conversation closed since then no longer holds anything
    /// back.
    fn held_back(&self) -> Option<String> {
        self.refusal().map(|refusal| {
            format!(
                "Held back at that attempt by:\n{}",
                refusal.details().join("\n")
            )
        })
    }

    /// What the header adds when a newer installed build outranks the
    /// refusal's own warning: which update was stopped, why, and that
    /// reopening windows, which retries it, asks again.
    fn superseded_refusal(&self) -> Option<String> {
        let refusal = self.refusal()?;
        let job = self.job.as_ref()?;
        Some(format!(
            "Switching to {} was stopped: {}. Reopening windows asks again.\n{}",
            job.version,
            refusal.summary(),
            self.held_back()?
        ))
    }

    /// The header's account of what went wrong with the last update, and
    /// the way on from it.
    fn problem(&self) -> Option<(String, Action)> {
        let error = self.error.as_ref()?;
        let outcome = if self.refusal().is_some() {
            "Update not installed"
        } else {
            "Update failed"
        };
        Some(match &self.result {
            Some(UpdateState::Available { release }) => (
                format!("{outcome}: {error}. Retry update to {}", release.version),
                Action::Apply,
            ),
            _ => (format!("{outcome}: {error}. Check again"), Action::CheckNow),
        })
    }

    fn updating(&self) -> bool {
        self.applying || self.active_job().is_some()
    }

    fn active_job(&self) -> Option<&str> {
        self.job
            .as_ref()
            .filter(|job| !job.phase.is_terminal())
            .map(|job| job.id.as_str())
    }
}

impl Cagents {
    fn spawn_apply_release(release: crate::update::Release) -> Task<Message> {
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::update::apply(&release).map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::UpdateUi(Action::Applied(result.map(Box::new)))
        })
    }

    fn remember_update_notice_record(
        &mut self,
        job_id: &str,
        mut record: notice::UpdateNoticeRecord,
    ) {
        if let Some(existing) = self.update_ui.notice_records.get(job_id)
            && existing.technical_details == record.technical_details
        {
            record.details_expanded = existing.details_expanded;
        }
        self.update_ui
            .notice_records
            .insert(job_id.to_owned(), record);
        while self.update_ui.notice_records.len() > MAX_NOTICE_RECORDS {
            let Some(oldest) = self
                .update_ui
                .notice_records
                .keys()
                .find(|key| key.as_str() != job_id)
                .cloned()
            else {
                break;
            };
            self.update_ui.notice_records.remove(&oldest);
        }
    }

    fn decide_update(&mut self, choice: crate::update::UpdateChoice) -> Task<Message> {
        let Some(confirmation) = self.update_ui.confirmation.take() else {
            return Task::none();
        };
        self.submit_update_choice(confirmation.nonce, choice)
    }

    fn submit_update_choice(
        &mut self,
        nonce: String,
        choice: crate::update::UpdateChoice,
    ) -> Task<Message> {
        self.submit_update_decision(nonce, move |id, nonce| {
            crate::update::decide(id, nonce, choice)
        })
    }

    fn submit_update_decision(
        &mut self,
        nonce: String,
        decide: impl FnOnce(&str, &str) -> Result<(), crate::update::UpdateError> + Send + 'static,
    ) -> Task<Message> {
        let Some(job) = &self.update_ui.job else {
            return Task::none();
        };
        let id = job.id.clone();
        self.update_ui.submitted_confirmation = Some(nonce.clone());
        cosmic::task::future(async move {
            let expected_job = id.clone();
            let expected_nonce = nonce.clone();
            let result = tokio::task::spawn_blocking(move || {
                use crate::update::UpdateError;
                decide(&id, &nonce).map_err(|error| match error {
                    UpdateError::DecisionExpired | UpdateError::DecisionAlreadySubmitted => {
                        error.to_string()
                    }
                    _ => format!("Could not send your update choice. {error}"),
                })
            })
            .await
            .map_err(|error| format!("Could not send your update choice. {error}"))
            .and_then(|result| result);
            Message::UpdateUi(Action::Decided {
                job: expected_job,
                nonce: expected_nonce,
                result,
            })
        })
    }

    fn confirm_update(
        &mut self,
        nonce: String,
        choice: crate::update::UpdateChoice,
    ) -> Task<Message> {
        let Some(confirmation) = &self.update_ui.confirmation else {
            return Task::none();
        };
        if confirmation.nonce != nonce
            || !confirmable(confirmation)
            || matches!(choice, crate::update::UpdateChoice::InterruptNow)
                && initial_interruptions(confirmation).is_none()
        {
            return Task::none();
        }
        self.decide_update(choice)
    }

    pub(super) fn update_dialog(&self) -> Option<Element<'_, Message>> {
        use crate::update::impact::Disposition;
        let confirmation = self.update_ui.confirmation.as_ref()?;
        let preview = &confirmation.preview;
        let title: Element<'_, Message> =
            widget::selectable_text(format!("Update to {}?", preview.candidate.version))
                .size(design::TEXT_TITLE)
                .line_height(iced::widget::text::LineHeight::Absolute(
                    design::LINE_TITLE.into(),
                ))
                .font(design::title_font())
                .width(Length::Fill)
                .into();
        // Read what changes before every window restarts for it.
        let heading = match self.release_notes_for(&preview.candidate.version) {
            Some(url) => widget::row::with_children(vec![title, release_notes_button(url)])
                .align_y(Alignment::Center)
                .spacing(space::S)
                .into(),
            None => title,
        };
        let terminal_confirmation = confirmation.stop.is_some();
        let interruptions = initial_interruptions(confirmation);
        let choosing_when = interruptions.is_some();
        let mut body = vec![
            heading,
            notice_body(if terminal_confirmation {
                "Stopping live work needs confirmation in a terminal."
            } else {
                preview_summary(preview)
            }),
        ];
        let terminal_input_waits = interruptions
            .as_ref()
            .is_some_and(|impact| impact.terminal_input_waits);
        if let Some(impact) = interruptions {
            body.push(notice_body(interruption_choice_summary(impact)));
        }
        let mut rows = Vec::new();
        if terminal_confirmation {
            // The worker's list and command replace the old refusal details in
            // the existing bounded area, keeping Cancel and Copy details visible.
            rows.push(notice_body(confirmation_message(
                confirmation,
                self.update_ui.job.as_ref(),
            )));
        } else if let Some(daemon) = &preview.daemon {
            if let Some(attention) = attention_summary(daemon) {
                body.push(
                    widget::selectable_text(attention)
                        .size(design::TEXT_BODY)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .width(Length::Fill)
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .into(),
                );
            }
            // Keep genuine active blockers before parkable idle sessions and ordinary outcomes.
            let mut sessions: Vec<_> = daemon.sessions.iter().collect();
            sessions.sort_by_key(|session| {
                (
                    session.disposition != Disposition::Blocked,
                    session.is_parkable_idle(),
                    !session.reason.unconfirmed_agent_run(),
                )
            });
            rows.extend(
                sessions
                    .into_iter()
                    .map(|session| self.update_session_row(preview, session, choosing_when)),
            );
            rows.extend(daemon.review_notices().into_iter().map(notice_body));
        }
        if !rows.is_empty() {
            body.push(dialog_ui::scrolled_region(
                widget::column::with_children(rows).spacing(space::M),
                320.0,
            ));
        }
        // The way past a blocker that waiting won't clear follows what it is.
        if let Some(handoff) = terminal_handoff(confirmation) {
            body.push(notice_body(handoff));
        }
        if !choosing_when
            && !terminal_confirmation
            && let Some(daemon) = &preview.daemon
            && let Some((label, policy)) = policy_choice(daemon)
        {
            body.push(
                crate::ui_controls::button::secondary(label)
                    .on_press(Message::UpdateUi(Action::ChoosePolicy(policy)))
                    .into(),
            );
        }
        let confirm =
            |action: fn(String) -> Action| Message::UpdateUi(action(confirmation.nonce.clone()));
        let mut actions = vec![
            crate::ui_controls::button::quiet("Copy details")
                .id(widget::Id::new("update.copy"))
                .on_press(Message::UpdateUi(Action::CopyDetails))
                .into(),
            iced::widget::Space::new().width(Length::Fill).into(),
            crate::ui_controls::button::secondary("Cancel")
                .id(cancel_id())
                .on_press(Message::UpdateUi(Action::CancelApply))
                .into(),
        ];
        if choosing_when {
            actions.push(
                crate::ui_controls::button::secondary("Update when idle")
                    .id(widget::Id::new("update.when-idle"))
                    .on_press(confirm(Action::ConfirmApply))
                    .into(),
            );
            actions.push(
                crate::ui_controls::button::primary("Update now")
                    .instead("Interrupt after input arrives", terminal_input_waits)
                    .id(confirm_id())
                    .on_press(confirm(Action::ConfirmInterrupt))
                    .into(),
            );
        } else if let Some((park_label, items_digest)) = park_idle_offer(confirmation) {
            actions.push(
                crate::ui_controls::button::primary(park_label)
                    .id(confirm_id())
                    .on_press(Message::UpdateUi(Action::ConfirmParkIdle {
                        nonce: confirmation.nonce.clone(),
                        items_digest,
                    }))
                    .into(),
            );
        } else {
            actions.push(
                crate::ui_controls::button::primary("Update and reopen")
                    .instead("Continue in terminal", terminal_confirmation)
                    .instead(
                        "Update after input arrives",
                        preview.daemon.as_ref().is_some_and(
                            crate::update::impact::DaemonImpact::settling_terminal_input,
                        ),
                    )
                    .instead("Update when idle", waits_for_idle(preview))
                    .id(confirm_id())
                    .on_press_maybe(
                        confirmable(confirmation).then(|| confirm(Action::ConfirmApply)),
                    )
                    .into(),
            );
        }
        let actions = widget::row::with_children(actions)
            .align_y(Alignment::Center)
            .spacing(space::S);
        // A short window scrolls what the update affects; Cancel and the
        // update stay in reach.
        Some(dialog_ui::overlay(
            dialog_ui::tall_confirmation_surface(
                dialog_ui::Question::InstallUpdate,
                widget::column::with_children(body).spacing(space::L),
                actions,
                600.0,
                720.0,
            ),
            Some(Message::UpdateUi(Action::CancelApply)),
            1.0,
        ))
    }

    /// One session of the preview: what it is, what becomes of it, and why.
    /// A session that blocks the update offers the way to it, when this
    /// window is the one holding its tab.
    fn update_session_row<'a>(
        &self,
        preview: &crate::update::impact::Preview,
        session: &crate::update::impact::SessionImpact,
        choosing_when: bool,
    ) -> Element<'a, Message> {
        use crate::update::impact::{Disposition, SessionKind, WaitReason};
        let working = choosing_when
            && session.kind == SessionKind::NativeChat
            && session.disposition == Disposition::WaitsForIdle
            && session.wait_reason() != Some(WaitReason::TerminalInput);
        let review = preview.session_review(session);
        let label = if working {
            "Working"
        } else if session.is_parkable_idle() {
            "Can park"
        } else {
            review.label()
        };
        let mut header = vec![
            widget::selectable_text(review.title)
                .size(design::TEXT_HEADING)
                .font(design::heading_font())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
            crate::ui_controls::badge(label, disposition_tone(session.disposition)),
        ];
        if session.disposition == Disposition::Blocked && self.session_card(session.id).is_some() {
            header.push(
                crate::ui_controls::button::secondary("Show")
                    .name(format!("Show {}", session.title))
                    .on_press(Message::UpdateUi(Action::ShowSession(session.id)))
                    .into(),
            );
        }
        let mut row = widget::column::with_children(vec![
            widget::row::with_children(header)
                .align_y(Alignment::Center)
                .spacing(space::S)
                .into(),
        ]);
        if !working
            || !session.interrupted_subagents.is_empty()
            || review.warns_about_agent_run
            || session.settles_terminal_input()
        {
            row = row.push(notice_detail(review.reason));
        }
        row.spacing(space::XXS).into()
    }

    /// The open tab in this window that shows a daemon session, and the
    /// channel it belongs to.
    pub(super) fn session_card(
        &self,
        id: crate::model::TerminalId,
    ) -> Option<(CardId, Option<ChannelId>)> {
        let card = self
            .durable
            .cards
            .iter()
            .find(|card| {
                card.existence.is_open()
                    && match &card.kind {
                        CardKind::Terminal(session) => session.id == id,
                        CardKind::Chat(session) => session.id == id,
                        _ => false,
                    }
            })?
            .id;
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map(|channel| channel.id);
        (channel.is_some() || self.workspace.card(card).is_some()).then_some((card, channel))
    }

    /// The release notes of the available release, when it is `version`.
    fn release_notes_for(&self, version: &str) -> Option<&str> {
        match &self.update_ui.result {
            Some(UpdateState::Available { release }) if release.version == version => {
                Some(release.url.as_str())
            }
            _ => None,
        }
    }

    pub(super) fn window_update_blocker(&self) -> Option<&'static str> {
        if self.window_close_save.is_some() {
            return Some("Wait for the window to finish saving before updating.");
        }

        if self.operation_recovery_pending() {
            return Some("Finish or resolve retained file operations before updating this window.");
        }

        if self.other_modal_is_open()
            || self.has_active_worktree_operations()
            || self.project_ui.deletion_running()
            || self.channel_ui.deletion_running()
            || self
                .sidebar_model
                .source_control
                .as_ref()
                .is_some_and(|source| source.busy())
            || !self.settings_pending.is_empty()
            || self.chat_ui.transition_pending()
            || self.chat_ui.closing_in_background()
        {
            return Some("Finish pending operations and dialogs before updating.");
        }
        if let Some(reason) = self.parked_chat_restart_blocker() {
            return Some(reason);
        }
        for runtime in self.cards.values() {
            match runtime {
                CardRuntime::Repository(repository) if repository.blocks_navigation() => {
                    return Some("Save or discard open editor changes before updating.");
                }
                CardRuntime::Chat(chat) => {
                    if let Some(reason) = chat.restart_blocker() {
                        return Some(reason);
                    }
                }
                CardRuntime::PullRequests(pane) => {
                    if let Some(reason) = pane.review.restart_blocker() {
                        return Some(reason);
                    }
                }
                _ => {}
            }
        }
        None
    }

    pub(super) fn has_update_control(&self) -> bool {
        self.update_ui.updating()
            || self.update_ui.error.is_some()
            || self.update_ui.superseded.is_some()
            || matches!(self.update_ui.result, Some(UpdateState::Available { .. }))
    }

    pub(super) fn update_subscription(&self) -> Subscription<Message> {
        // An install performed under this window breaks every terminal it owns
        // the moment the daemon restarts, so the window has to notice on its
        // own timescale rather than on the release check's. This needs no
        // instance gate: only an executable inside an installation tree, which
        // a source build never is, watches at all.
        let installation = if self.update_ui.watch_installation && self.refresh_ui.focused {
            iced::time::every(INSTALLATION_INTERVAL)
                .map(|_| Message::UpdateUi(Action::InspectInstallation))
        } else {
            Subscription::none()
        };
        let active_job = self.update_ui.active_job();
        // Older workers publish a failure before their last recovery verdict.
        // This window may still present Installing until their deadline,
        // even if that worker stops publishing while it holds the lease.
        let legacy_finishing =
            self.update_ui.job.as_ref().is_some_and(|job| {
                job.phase == UpdatePhase::Installing && job.recorded_by.is_none()
            });
        let poll = self.update_ui.poll_retry
            || legacy_finishing
            || active_job
                .is_some_and(|id| self.update_ui.listening_for_progress.as_deref() != Some(id));
        let progress = if let Some(job) = active_job {
            // The lease observer is one-shot. Register it only once we have
            // seen a job whose worker has taken custody of the lease.
            let watch = Subscription::run_with(ProgressScope::Job(job.to_owned()), watch_progress)
                .map(Message::UpdateUi);
            let fallback = if poll {
                iced::time::every(Duration::from_secs(1)).map(|_| Message::UpdateUi(Action::Poll))
            } else {
                Subscription::none()
            };
            Subscription::batch([watch, fallback])
        } else if poll {
            iced::time::every(Duration::from_secs(1)).map(|_| Message::UpdateUi(Action::Poll))
        } else if self.update_ui.applying {
            Subscription::none()
        } else {
            // Development instances can observe their read-only fixture but
            // have no installed release to check for.
            let installed = crate::instance::NAME != "development";
            let release = if installed && self.settings.check_for_updates {
                iced::time::every(background_check_interval(self.update_ui.check_failures))
                    .map(|_| Message::UpdateUi(Action::Check))
            } else {
                Subscription::none()
            };
            let watch_worker = installed && self.update_ui.watch_installation;
            #[cfg(feature = "development")]
            let watch_worker = watch_worker || self.update_ui.watch_review_fixture;
            let worker = if watch_worker {
                Subscription::run_with(
                    ProgressScope::Installation(self.update_ui.discovery_watch),
                    watch_progress,
                )
                .map(Message::UpdateUi)
            } else {
                Subscription::none()
            };
            let about = if installed
                && self.settings.check_for_updates
                && self.refresh_ui.focused
                && self.about_visible()
            {
                // Restarts, and so asks again, each time About comes into
                // view or the window is focused with it showing.
                Subscription::run_with("about-shown", |_| {
                    iced::stream::channel(1, async |mut output| {
                        let _ = output.send(Action::AboutShown).await;
                        std::future::pending::<()>().await;
                    })
                })
                .map(Message::UpdateUi)
            } else {
                Subscription::none()
            };
            Subscription::batch([release, worker, about])
        };
        Subscription::batch([progress, installation])
    }

    /// Whether About coming into view should look for a release: automatic
    /// checks are on and the last attempt is over [`ABOUT_STALE`] old.
    fn about_check_due(&self) -> bool {
        self.settings.check_for_updates
            && self
                .update_ui
                .last_attempt
                .is_none_or(|attempt| attempt.elapsed() >= ABOUT_STALE)
    }

    /// Whether a Settings pane the user can see shows the About page.
    fn about_visible(&self) -> bool {
        self.settings_category == SettingsCategory::About
            && self.durable.cards.iter().any(|card| {
                card.kind == CardKind::Settings
                    && card.existence.is_open()
                    && self.workspace.visibility(card.id) == Some(VisibilityClass::Visible)
            })
    }

    /// Focus returning is when a stale window is about to be used again.
    pub(super) fn installation_focus_regained(&mut self) -> Task<Message> {
        if std::mem::take(&mut self.update_ui.discovery_watch_failed) {
            self.update_ui.discovery_watch = self.update_ui.discovery_watch.wrapping_add(1);
        }
        // A first look that failed for a passing reason (a descriptor limit,
        // an unreadable marker) must not blind the window for good. A source
        // build stays off: it is never inside an installation tree.
        if !self.update_ui.watch_installation {
            self.update_ui.watch_installation = crate::update::runs_from_installation();
        }
        self.update_update_ui(Action::InspectInstallation)
    }

    /// The update this window watches waiting for conversations to become
    /// idle, once the person has confirmed it and its review is away.
    pub(super) fn idle_wait(&self) -> Option<IdleWait<'_>> {
        let job = self.update_ui.job.as_ref()?;
        let confirmation = job
            .active_confirmation()
            .filter(|_| job.phase == UpdatePhase::WaitingForIdle)?;
        // A review this window is showing again speaks for itself.
        if self.update_ui.confirmation.is_some() {
            return None;
        }
        Some(IdleWait { job, confirmation })
    }

    /// Whether a confirmed update holds new turns in the conversation `id`:
    /// it replaces the daemon, which stops or waits for that conversation's
    /// provider. A prompt written meanwhile waits in the composer's queue and
    /// goes once the update is installed or given up. A provider that lives
    /// through the update keeps taking prompts.
    pub(super) fn update_holds_turns(&self, id: crate::model::TerminalId) -> bool {
        self.update_held_turns()
            .is_some_and(|held| held.contains(&id))
    }

    /// Whether a confirmed update holds new turns in any conversation.
    fn update_holds_any_turns(&self) -> bool {
        self.update_held_turns()
            .is_some_and(|held| !held.is_empty())
    }

    /// The conversations whose new turns the update holds, from its
    /// confirmation until it is installed or given up.
    fn update_held_turns(&self) -> Option<&HashSet<crate::model::TerminalId>> {
        let job = self.update_ui.job.as_ref()?;
        // A confirmed update can ask again, after it has started holding
        // turns: they stay held until it is installed or given up.
        matches!(
            job.phase,
            UpdatePhase::AwaitingConfirmation
                | UpdatePhase::WaitingForIdle
                | UpdatePhase::ClosingWindows
                | UpdatePhase::Installing
        )
        .then_some(())?;
        self.update_ui
            .held_turns
            .as_ref()
            .filter(|(held_by, _)| *held_by == job.id)
            .map(|(_, held)| held)
    }

    /// Remembers what the update holds while its confirmation says, for the
    /// windows' closing after it no longer does. Called on every change to
    /// the job, so the queries above need not read the confirmation again.
    fn remember_held_turns(&mut self) {
        let Some(job) = self.update_ui.job.as_ref() else {
            self.update_ui.held_turns = None;
            return;
        };
        match job.phase {
            UpdatePhase::WaitingForIdle | UpdatePhase::ClosingWindows | UpdatePhase::Installing => {
                if let Some(confirmation) = &job.confirmation {
                    self.update_ui.held_turns = Some((job.id.clone(), held_turns(confirmation)));
                }
            }
            // Asked again after confirming, the same update keeps what it
            // holds; a review never confirmed holds nothing.
            UpdatePhase::AwaitingConfirmation
                if self
                    .update_ui
                    .held_turns
                    .as_ref()
                    .is_some_and(|(held_by, _)| *held_by == job.id) => {}
            _ => self.update_ui.held_turns = None,
        }
    }

    /// How wide the header's update control is, for the tab strip to leave
    /// room for it: an icon, or the waiting update's labelled chip.
    pub(super) fn update_control_width(&self) -> f32 {
        if !self.has_update_control() {
            return 0.0;
        }
        match self.idle_wait() {
            Some(wait) => {
                let label = wait.label();
                let text = match &self.update_ui.waiting_chip {
                    Some((measured, width)) if *measured == label => *width,
                    _ => super::chrome_ui::measure_tab_title(&label),
                };
                design::ROW_ICON_SIZE as f32 + space::XS + 2.0 * space::S + text + 4.0
            }
            None => design::PRIMARY_CONTROL_SIZE + 4.0,
        }
    }

    /// The waiting update's header chip: what it waits for at a glance,
    /// opening the list and the ways out of the wait.
    fn waiting_control(&self, wait: &IdleWait<'_>, open: bool) -> Element<'_, Message> {
        let label = wait.label();
        let remaining = wait.remaining();
        let tooltip = if remaining.is_empty() {
            format!("Updating to {}", wait.job.version)
        } else {
            format!(
                "Updating to {} once these finish their current work:\n{}",
                wait.job.version,
                remaining
                    .iter()
                    .map(|(_, title, _)| title.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        let content = widget::row::with_children(vec![
            widget::icon(Icon::Update.into())
                .size(design::ROW_ICON_SIZE)
                .into(),
            widget::text(label)
                .size(design::TEXT_BODY)
                .line_height(iced::widget::text::LineHeight::Absolute(
                    design::LINE_BODY.into(),
                ))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center);
        let enabled = !self.modal_is_open();
        let button = widget::button::custom(
            widget::container(content)
                .class(design::transparent())
                .center_y(Length::Fill),
        )
        .name(tooltip.clone())
        .selected(open)
        .class(crate::ui_controls::control_style(open, None))
        .height(design::PRIMARY_CONTROL_SIZE)
        .padding([0.0, space::S])
        .id(widget::Id::new(WAITING_CONTROL_ID))
        .on_press_maybe(enabled.then_some(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
        let anchor = if open {
            button.into()
        } else {
            crate::interaction::tooltip(button, tooltip)
        };
        self.chrome_popover(chrome_ui::Popup::Update, anchor, open && enabled)
    }

    /// Who the update still waits for and what updating now would interrupt.
    pub(super) fn waiting_popover(&self, wait: &IdleWait<'_>) -> Element<'_, Message> {
        let remaining = wait.remaining();
        let heading = widget::row::with_children(vec![
            design::heading(format!("Update to {} is waiting", wait.job.version))
                .width(Length::Fill)
                .into(),
            crate::ui_controls::icon_button(Icon::Close, "Close")
                .id(widget::Id::new(WAITING_CLOSE_ID))
                .on_press(chrome_ui::Popup::Update.close().dismiss())
                .into(),
        ])
        .align_y(Alignment::Center)
        .spacing(space::S);
        let summary = waiting_summary(wait.conversations() + wait.terminals(), wait.terminals());
        let mut body = vec![heading.into(), notice_body(summary)];
        if !remaining.is_empty() {
            let rows: Vec<Element<'_, Message>> = remaining
                .into_iter()
                .map(|(id, title, reason)| -> Element<'_, Message> {
                    let mut header: Vec<Element<'_, Message>> = vec![
                        widget::text(title)
                            .size(design::TEXT_BODY)
                            .font(design::heading_font())
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .width(Length::Fill)
                            .into(),
                    ];
                    if self.session_card(id).is_some() {
                        header.push(
                            crate::ui_controls::button::quiet("Show")
                                .id(widget::Id::new(waiting_show_id(id)))
                                .on_press(Message::UpdateUi(Action::ShowSession(id)))
                                .into(),
                        );
                    }
                    widget::column::with_children(vec![
                        widget::row::with_children(header)
                            .align_y(Alignment::Center)
                            .spacing(space::S)
                            .into(),
                        notice_detail(reason),
                    ])
                    .spacing(space::XXS)
                    .into()
                })
                .collect();
            body.push(dialog_ui::scrolled_region(
                widget::column::with_children(rows).spacing(space::S),
                240.0,
            ));
        }
        if let Some(time) = wait.gives_up_at() {
            body.push(notice_detail(format!(
                "If any are still working at {time}, the update stops without installing anything."
            )));
        }
        let mut actions = vec![
            crate::ui_controls::button::secondary("Cancel update")
                .id(widget::Id::new(WAITING_CANCEL_ID))
                .on_press(Message::UpdateUi(Action::CancelWaiting {
                    job: wait.job.id.clone(),
                    nonce: wait.confirmation.nonce.clone(),
                }))
                .into(),
            iced::widget::Space::new().width(Length::Fill).into(),
        ];
        if let Some(impact) = interruptions_available(wait.confirmation) {
            body.push(notice_body(interruption_choice_summary(impact)));
            actions.push(
                crate::ui_controls::button::primary("Update now")
                    .id(widget::Id::new(WAITING_NOW_ID))
                    .on_press(Message::UpdateUi(Action::InterruptWaiting(
                        wait.confirmation.nonce.clone(),
                    )))
                    .into(),
            );
        }
        body.push(
            widget::row::with_children(actions)
                .align_y(Alignment::Center)
                .spacing(space::S)
                .into(),
        );
        widget::container(widget::column::with_children(body).spacing(space::M))
            .padding(6.0)
            .width(design::NOTICE_POPOVER_WIDTH)
            .into()
    }

    /// The waiting popover's controls in the order it draws them.
    pub(super) fn waiting_focus_ring(&self) -> Vec<std::borrow::Cow<'static, str>> {
        use std::borrow::Cow;
        let Some(wait) = self.idle_wait() else {
            return vec![Cow::Borrowed(WAITING_CONTROL_ID)];
        };
        let remaining = wait.remaining();
        let mut ring = vec![Cow::Borrowed(WAITING_CLOSE_ID)];
        ring.extend(
            remaining
                .iter()
                .filter(|(id, _, _)| self.session_card(*id).is_some())
                .map(|(id, _, _)| Cow::Owned(waiting_show_id(*id))),
        );
        ring.push(Cow::Borrowed(WAITING_CANCEL_ID));
        if interruptions_available(wait.confirmation).is_some() {
            ring.push(Cow::Borrowed(WAITING_NOW_ID));
        }
        ring
    }

    pub(super) fn update_control(&self) -> Option<Element<'_, Message>> {
        if let Some(wait) = self.idle_wait() {
            return Some(self.waiting_control(&wait, self.update_popup_is_open()));
        }
        let state = &self.update_ui;
        let mut held_back = None;
        let (icon, label, action) = if state.updating() {
            (
                Icon::Update,
                state.job.as_ref().map_or_else(
                    || "Preparing application update".to_owned(),
                    |job| {
                        format!(
                            "Updating to {}: {}",
                            job.version,
                            notice::compact_progress_message(&job.message)
                        )
                    },
                ),
                state
                    .job
                    .as_ref()
                    .and_then(UpdateJob::active_confirmation)
                    .map(|_| Message::UpdateUi(Action::ReviewJob)),
            )
        } else if state.restarting {
            (
                Icon::Update,
                "Saving and reopening windows with the installed build".to_owned(),
                None,
            )
        } else if state.superseded.is_some() {
            // Reopening retries the installed update. When a review refused
            // it, this outranks the warning that names why, so carry that,
            // and keep the warning icon so it shows without a hover.
            held_back = state.superseded_refusal();
            (
                if held_back.is_some() {
                    Icon::Warning
                } else {
                    Icon::Update
                },
                "A newer build is installed; reopen windows to use it".to_owned(),
                Some(Message::UpdateUi(Action::Restart)),
            )
        } else if let Some((label, action)) = state.problem() {
            held_back = state.held_back();
            (Icon::Warning, label, Some(Message::UpdateUi(action)))
        } else if let Some(UpdateState::Available { release }) = &state.result {
            (
                Icon::Update,
                format!(
                    "Update to {} (saves and restarts application windows)",
                    release.version
                ),
                Some(Message::UpdateUi(Action::Apply)),
            )
        } else {
            return None;
        };
        // `window_update_blocker` already computes the actionable reason this
        // window would refuse the update; without consulting it here the
        // control stays live, `update::apply` runs, and the refusal only
        // surfaces asynchronously through the notices popover.
        let blocker = matches!(
            action,
            Some(Message::UpdateUi(Action::Apply | Action::Restart))
        )
        .then(|| self.window_update_blocker())
        .flatten();
        let label = match blocker {
            Some(reason) => format!("{label} — {reason}"),
            None => label,
        };
        // The label is also the control's tooltip.
        let label = match held_back {
            Some(held_back) => format!("{label}\n{held_back}"),
            None => label,
        };
        let enabled = !self.modal_is_open() && action.is_some() && blocker.is_none();
        Some(
            crate::ui_controls::icon_button(icon, label)
                .selected(true)
                .on_press_maybe(enabled.then_some(action).flatten())
                .id(widget::Id::new("application-update"))
                .into(),
        )
    }

    fn open_update_log(&mut self, path: &std::path::Path) -> Task<Message> {
        match Url::from_file_path(path) {
            Ok(url) => self.open_external_url(url),
            Err(()) => {
                self.status = Some(TransientNotice::error(format!(
                    "Could not open the update log at {}",
                    path.display()
                )));
                Task::none()
            }
        }
    }

    /// Asks the release server whether a newer build exists. A check the
    /// user asked for joins one already in flight rather than racing it;
    /// one it or About started reports its failure on About.
    fn start_update_check(&mut self, origin: CheckOrigin) -> Task<Message> {
        if !crate::update::discovers_releases() || self.update_ui.updating() {
            return Task::none();
        }
        // A check already running reports to the person who asked for one;
        // otherwise it keeps the origin it started with.
        if origin == CheckOrigin::Person {
            self.update_ui.check_origin = origin;
            self.update_ui.check_error = None;
            // The header's "Check again" after a failed update lands here.
            self.update_ui.error = None;
        }
        if std::mem::replace(&mut self.update_ui.checking, true) {
            return Task::none();
        }
        self.update_ui.check_origin = origin;
        self.update_ui.last_attempt = Some(std::time::Instant::now());
        cosmic::task::future(async {
            let result = tokio::task::spawn_blocking(|| {
                crate::update::check(&crate::update::CancellationToken::default())
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::UpdateUi(Action::Checked(result))
        })
    }

    /// The About page's account of updates: what this build is, what the
    /// last check found, and whether one can run now.
    pub(super) fn update_summary(&self) -> UpdateSummary {
        self.summarize_updates(crate::instance::NAME == "development")
    }

    /// `development` builds never check, whatever else is true.
    fn summarize_updates(&self, development: bool) -> UpdateSummary {
        let state = &self.update_ui;
        let now = std::time::SystemTime::now();
        let available = match &state.result {
            Some(UpdateState::Available { release }) => {
                Some((release.version.clone(), release.url.clone()))
            }
            _ => None,
        };
        // A development build checks only for a native evidence fixture's
        // release, and then reports that check as an installed build would.
        let quiet = development && state.result.is_none() && state.check_error.is_none();
        let installer = match &state.result {
            Some(UpdateState::InstallerAvailable { release, command }) => {
                Some((release.url.clone(), command.clone()))
            }
            _ => None,
        };
        let failed_job = match &state.result {
            Some(UpdateState::Current { version }) => state
                .job
                .as_ref()
                .filter(|job| job.is_failed_newer_release(version)),
            _ => None,
        };
        // The last check failed. Background checks that never got through
        // (a laptop starting offline) stay quiet until one has succeeded.
        let check_failed = state.check_error.is_some()
            || (state.check_failures > 0 && state.last_checked.is_some());
        let (status, failed) = if state.checking {
            ("Checking for updates…".to_owned(), false)
        } else if let Some(error) = &state.check_error {
            (format!("Could not check for updates: {error}"), true)
        } else if quiet {
            (
                "Update checks are off in development builds".to_owned(),
                false,
            )
        } else if let Some(job) = failed_job {
            (notice::present_update_failure(job).summary, true)
        } else {
            match &state.result {
                Some(UpdateState::Available { release }) => {
                    (format!("cagents {} is available", release.version), false)
                }
                Some(UpdateState::InstallerAvailable { release, .. }) => (
                    format!(
                        "cagents {} is available. Copy the installer command and run it in \
                         Terminal; it explains how to stop cagents first.",
                        release.version
                    ),
                    false,
                ),
                _ if check_failed => ("Could not check for updates".to_owned(), true),
                Some(UpdateState::Current { .. }) => ("cagents is up to date".to_owned(), false),
                Some(UpdateState::Unsupported { reason }) => (reason.clone(), false),
                None => ("Not checked yet".to_owned(), false),
            }
        };
        let detail = match (state.last_checked, self.settings.check_for_updates) {
            _ if quiet => {
                "A source build does not download releases; install cagents to update it.".into()
            }
            (Some(checked), automatic) => {
                let last = if check_failed {
                    "Last successful check"
                } else {
                    "Last checked"
                };
                let last = format!("{last} {}.", elapsed_label(checked, now));
                if automatic {
                    format!("{last} {}", next_check_label(state.check_failures))
                } else {
                    last
                }
            }
            (None, true) if state.check_failures == 0 => {
                "Checks at startup and every six hours.".into()
            }
            (None, true) => next_check_label(state.check_failures),
            (None, false) => "Automatic checks are off.".into(),
        };
        // Automatic checks keep the page current; a button is offered only
        // to recover from a failure, or to check when they are off.
        // A failed update is recovered from its log, not by checking again.
        let open_log = failed_job.is_some_and(|job| !job.log_path.as_os_str().is_empty());
        let check_label = if quiet || state.checking {
            None
        } else if !self.settings.check_for_updates {
            Some("Check for updates")
        } else if check_failed {
            Some("Try again")
        } else if failed_job.is_some() || state.check_failures == 0 {
            None
        } else {
            // Still retrying quietly, but the person may ask now.
            Some("Try again")
        };
        UpdateSummary {
            status,
            failed,
            check_label,
            open_log,
            can_check: !development && !state.checking && !state.updating(),
            apply_blocker: available
                .as_ref()
                .and_then(|_| self.window_update_blocker()),
            available,
            installer,
            detail,
        }
    }

    /// Applies `action`. When it brings the update's review up, the keyboard
    /// moves into it, onto the answer [`dialog_ui::Question::InstallUpdate`]
    /// opens on; a review already up keeps the focus the person gave it as
    /// later polls refresh it.
    pub(super) fn update_update_ui(&mut self, action: Action) -> Task<Message> {
        let asked = self.update_ui.confirmation.is_some();
        let held = self.update_holds_any_turns();
        let task = self.apply_update_action(action);
        self.remember_held_turns();
        self.sync_chat_update_holds();
        // An update given up, or installed while this window stayed open,
        // lets the prompts it held go, in the order they were written.
        let task = if held && !self.update_holds_any_turns() {
            Task::batch([task, self.dispatch_followups_held_for_update()])
        } else {
            task
        };
        // A wait that ended, or a review that came up, takes the popover.
        let task = Task::batch([task, self.reconcile_update_popup()]);
        let label = self.idle_wait().map(|wait| wait.label());
        if label.as_ref() != self.update_ui.waiting_chip.as_ref().map(|(label, _)| label) {
            self.update_ui.waiting_chip = label.map(|label| {
                let width = super::chrome_ui::measure_tab_title(&label);
                (label, width)
            });
        }
        if asked || self.update_ui.confirmation.is_none() {
            return task;
        }
        Task::batch([
            task,
            dialog_ui::Question::InstallUpdate.focus(cancel_id(), confirm_id()),
        ])
    }

    pub(super) fn resume_deferred_update_review(&mut self, task: Task<Message>) -> Task<Message> {
        if !self.update_ui.review_deferred || self.other_modal_is_open() {
            return task;
        }
        self.update_ui.review_deferred = false;
        Task::batch([task, self.update_update_ui(Action::Poll)])
    }

    fn apply_update_action(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Check => {
                if !self.settings.check_for_updates {
                    return Task::none();
                }
                self.start_update_check(CheckOrigin::Background)
            }
            Action::CheckNow => self.start_update_check(CheckOrigin::Person),
            Action::AboutShown => {
                if !self.about_check_due() {
                    return Task::none();
                }
                self.start_update_check(CheckOrigin::About)
            }
            Action::CopyInstallerCommand => match &self.update_ui.result {
                Some(UpdateState::InstallerAvailable { command, .. }) => {
                    chat_ui::invalidate_copy_intent();
                    let command = command.clone();
                    self.status = Some(TransientNotice::success("Copied the installer command"));
                    iced::clipboard::write(command)
                }
                _ => Task::none(),
            },
            Action::OpenReleaseNotes(url) => match Url::parse(&url) {
                Ok(url) => self.open_external_url(url),
                Err(error) => {
                    self.status = Some(TransientNotice::error(format!(
                        "Could not open the release notes: {error}"
                    )));
                    Task::none()
                }
            },
            Action::Checked(result) => {
                self.update_ui.checking = false;
                let origin = std::mem::take(&mut self.update_ui.check_origin);
                match result {
                    Ok(result) => {
                        self.update_ui.last_checked = Some(std::time::SystemTime::now());
                        self.update_ui.check_failures = 0;
                        self.update_ui.check_error = None;
                        // Only a release this window installs has a job to follow.
                        let supported = !matches!(
                            result,
                            UpdateState::Unsupported { .. }
                                | UpdateState::InstallerAvailable { .. }
                        );
                        if !self.update_ui.updating() {
                            self.update_ui.result = Some(result);
                        }
                        if supported {
                            return self.apply_update_action(Action::Poll);
                        }
                    }
                    Err(error) if origin == CheckOrigin::Person => {
                        // The header's "Check again" has already cleared the
                        // failure it showed, and `check_error` is only shown
                        // on the About page, so say so where the user is.
                        self.status = Some(TransientNotice::error(format!(
                            "Could not check for updates: {error}"
                        )));
                        self.update_ui.check_error = Some(error);
                    }
                    // About shows its own failure; the background check's
                    // schedule and backoff stay its own.
                    Err(error) if origin == CheckOrigin::About => {
                        self.update_ui.check_error = Some(error);
                    }
                    Err(error) => {
                        self.update_ui.check_failures =
                            self.update_ui.check_failures.saturating_add(1);
                        tracing::info!(
                            %error,
                            failures = self.update_ui.check_failures,
                            "background update check failed; retrying later"
                        );
                    }
                }
                Task::none()
            }
            Action::Apply => {
                if self.update_ui.updating() || self.window_update_blocker().is_some() {
                    return Task::none();
                }
                self.apply_update_action(Action::StartApply)
            }
            Action::ChoosePolicy(policy) => {
                self.decide_update(crate::update::UpdateChoice::Policy(policy))
            }
            Action::ShowSession(id) => {
                let Some((card, channel)) = self.session_card(id) else {
                    return Task::none();
                };
                // Cancelling would throw away a verified download to look at
                // one tab. The job keeps waiting; only its dialog steps aside.
                self.update_ui.set_aside = self.update_ui.job.as_ref().map(|job| job.id.clone());
                self.update_ui.confirmation = None;
                self.chrome_ui.close();
                let selected =
                    channel.map_or_else(Task::none, |channel| self.navigate_to_channel(channel));
                Task::batch([selected, cosmic::task::message(Message::FocusCard(card))])
            }
            Action::CopyDetails => {
                self.update_ui
                    .confirmation
                    .as_ref()
                    .map_or_else(Task::none, |confirmation| {
                        chat_ui::invalidate_copy_intent();
                        iced::clipboard::write(confirmation_details(
                            confirmation,
                            self.update_ui.job.as_ref(),
                        ))
                    })
            }
            Action::ToggleNoticeDetails(job_id) => {
                if let Some(record) = self.update_ui.notice_records.get_mut(&job_id) {
                    record.details_expanded = !record.details_expanded;
                }
                Task::none()
            }
            Action::CopyNoticeDetails(job_id) => {
                let Some(report) = self
                    .update_ui
                    .notice_records
                    .get(&job_id)
                    .map(notice::UpdateNoticeRecord::clipboard_report)
                else {
                    return Task::none();
                };
                chat_ui::invalidate_copy_intent();
                self.status = Some(TransientNotice::success("Copied update details"));
                iced::clipboard::write(report)
            }
            Action::OpenNoticeLog(job_id) => {
                let Some(path) = self
                    .update_ui
                    .notice_records
                    .get(&job_id)
                    .and_then(|record| record.log_path.clone())
                else {
                    return Task::none();
                };
                self.open_update_log(&path)
            }
            Action::OpenUpdateLog => {
                let Some(path) = self
                    .update_ui
                    .job
                    .as_ref()
                    .map(|job| job.log_path.clone())
                    .filter(|path| !path.as_os_str().is_empty())
                else {
                    return Task::none();
                };
                self.open_update_log(&path)
            }
            Action::ReviewJob => {
                self.update_ui.set_aside = None;
                if !self.other_modal_is_open() {
                    self.update_ui.confirmation = self
                        .update_ui
                        .job
                        .as_ref()
                        .and_then(|job| job.active_confirmation().cloned());
                }
                Task::none()
            }
            Action::ConfirmApply(nonce) => {
                self.confirm_update(nonce, crate::update::UpdateChoice::Confirm)
            }
            Action::ConfirmInterrupt(nonce) => {
                self.confirm_update(nonce, crate::update::UpdateChoice::InterruptNow)
            }
            Action::ConfirmParkIdle {
                nonce,
                items_digest,
            } => {
                let Some(confirmation) = &self.update_ui.confirmation else {
                    return Task::none();
                };
                let matches_current = confirmation.nonce == nonce
                    && park_idle_offer(confirmation)
                        .is_some_and(|(_, expected)| expected == items_digest);
                if !matches_current {
                    return Task::none();
                }
                self.decide_update(crate::update::UpdateChoice::StopListed { items_digest })
            }
            Action::CancelApply => self.decide_update(crate::update::UpdateChoice::Cancel),
            Action::InterruptWaiting(nonce) => {
                if !self.idle_wait().is_some_and(|wait| {
                    wait.confirmation.nonce == nonce
                        && interruptions_available(wait.confirmation).is_some()
                }) {
                    self.status = Some(TransientNotice::warning(
                        crate::update::UpdateError::DecisionExpired.to_string(),
                    ));
                    return Task::none();
                }
                self.chrome_ui.close();
                self.submit_update_choice(nonce, crate::update::UpdateChoice::InterruptNow)
            }
            Action::CancelWaiting { job, nonce } => {
                if self
                    .update_ui
                    .job
                    .as_ref()
                    .is_none_or(|current| current.id != job)
                {
                    return Task::none();
                }
                self.chrome_ui.close();
                self.submit_update_decision(nonce, |id, _| {
                    crate::update::cancel(id)?
                        .then_some(())
                        .ok_or(crate::update::UpdateError::DecisionExpired)
                })
            }
            Action::Decided { job, nonce, result } => {
                if self
                    .update_ui
                    .job
                    .as_ref()
                    .is_none_or(|current| current.id != job)
                    || self.update_ui.submitted_confirmation.as_ref() != Some(&nonce)
                {
                    return Task::none();
                }
                if let Err(error) = result {
                    self.update_ui.submitted_confirmation = None;
                    self.status = Some(TransientNotice::warning(error));
                }
                self.apply_update_action(Action::Poll)
            }
            Action::StartApply => {
                if self.update_ui.updating() {
                    return Task::none();
                }
                // The daemon handshake refuses a blocked update anyway; fail
                // here so the reason reaches the user as a notice instead of
                // an opaque asynchronous failure.
                if let Some(reason) = self.window_update_blocker() {
                    self.status = Some(TransientNotice::warning(reason.to_owned()));
                    return Task::none();
                }
                let Some(UpdateState::Available { release }) = &self.update_ui.result else {
                    return Task::none();
                };
                let cached = release.clone();
                self.update_ui.applying = true;
                self.update_ui.error = None;
                if !crate::update::discovers_releases() {
                    return Self::spawn_apply_release(*cached);
                }
                cosmic::task::future(async move {
                    let refreshed = refresh_feed_bounded(APPLY_FEED_REFRESH_TIMEOUT, |cancel| {
                        crate::update::check(&cancel).map_err(|error| error.to_string())
                    })
                    .await;
                    Message::UpdateUi(Action::ApplyRefreshed { cached, refreshed })
                })
            }
            Action::ApplyRefreshed { cached, refreshed } => {
                if !self.update_ui.applying || self.update_ui.active_job().is_some() {
                    self.update_ui.applying = false;
                    return Task::none();
                }
                if let Some(reason) = self.window_update_blocker() {
                    self.update_ui.applying = false;
                    self.status = Some(TransientNotice::warning(reason.to_owned()));
                    return Task::none();
                }
                if let Err(error) = &refreshed {
                    tracing::info!(
                        %error,
                        cached = %cached.version,
                        "release feed refresh before apply failed; proceeding with cached release"
                    );
                } else {
                    self.update_ui.last_checked = Some(std::time::SystemTime::now());
                    self.update_ui.check_failures = 0;
                    self.update_ui.check_error = None;
                }
                match resolve_apply_release(*cached, refreshed) {
                    ApplyFeedResolution::Apply(selected) => {
                        self.update_ui.result = Some(UpdateState::Available {
                            release: selected.clone(),
                        });
                        Self::spawn_apply_release(*selected)
                    }
                    ApplyFeedResolution::AlreadyCurrent { version } => {
                        self.update_ui.applying = false;
                        self.update_ui.result = Some(UpdateState::Current {
                            version: version.clone(),
                        });
                        self.status = Some(TransientNotice::success(format!(
                            "cagents {version} is already up to date"
                        )));
                        Task::none()
                    }
                    ApplyFeedResolution::UseInstaller { release, command } => {
                        self.update_ui.applying = false;
                        let version = release.version.clone();
                        self.update_ui.result =
                            Some(UpdateState::InstallerAvailable { release, command });
                        self.status = Some(TransientNotice::warning(format!(
                            "cagents {version} is available via the installer command in About settings"
                        )));
                        Task::none()
                    }
                }
            }
            Action::Applied(result) => {
                self.update_ui.applying = false;
                self.update_ui.restarting = false;
                match result {
                    Ok(job) => self.update_ui.job = Some(*job),
                    Err(error) => {
                        self.status = Some(TransientNotice::error(error.clone()));
                        self.update_ui.error = Some(error);
                    }
                }
                Task::none()
            }
            Action::DiscoveryWatchFailed(attempt) => {
                if self.update_ui.discovery_watch == attempt {
                    self.update_ui.discovery_watch_failed = true;
                }
                Task::none()
            }
            Action::ProgressWatch(job, listening) => {
                if self.update_ui.active_job() != Some(&job) {
                    return Task::none();
                }
                self.update_ui.listening_for_progress = listening.then_some(job);
                self.apply_update_action(Action::Poll)
            }
            Action::Poll => {
                if self.update_ui.polling {
                    self.update_ui.poll_again = true;
                    return Task::none();
                }
                self.update_ui.polling = true;
                let expected_job = self.update_ui.job.as_ref().map(|job| job.id.clone());
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(|| {
                        crate::update::status_for_ui().map_err(|error| error.to_string())
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                    Message::UpdateUi(Action::Polled(
                        expected_job,
                        result.map(|job| job.map(Box::new)),
                    ))
                })
            }
            Action::Polled(expected_job, result) => {
                let result = result.map(|job| job.map(|job| *job));
                self.update_ui.polling = false;
                let poll_again = std::mem::take(&mut self.update_ui.poll_again);
                if self.update_ui.job.as_ref().map(|job| &job.id) != expected_job.as_ref() {
                    return if self.update_ui.updating() || poll_again {
                        self.apply_update_action(Action::Poll)
                    } else {
                        Task::none()
                    };
                }
                let followup = if poll_again {
                    self.dispatch(Message::UpdateUi(Action::Poll))
                } else {
                    Task::none()
                };
                match result {
                    Ok(Some(job)) => {
                        self.update_ui.poll_retry = false;
                        self.update_ui.error = None;
                        if let Some(refusal) = job
                            .refusal
                            .as_ref()
                            .filter(|_| job.phase == UpdatePhase::Failed)
                        {
                            let summary = refusal.summary();
                            // Said as this window watches the review end; the
                            // header keeps the reasons for every later look,
                            // including a window opened after it ended.
                            if self.update_ui.job.as_ref().is_some_and(|shown| {
                                shown.id == job.id && !shown.phase.is_terminal()
                            }) {
                                self.status = Some(
                                    TransientNotice::warning(format!(
                                        "Update not installed: {summary}."
                                    ))
                                    .with_details(refusal.details().join("\n")),
                                );
                            }
                            self.update_ui.error = Some(summary);
                        } else if matches!(job.phase, UpdatePhase::Failed) {
                            let failure = notice::present_update_failure(&job);
                            self.update_ui.error = Some(failure.summary);
                            self.remember_update_notice_record(&job.id, failure.record);
                            let key = NoticeKey::UpdateVerification(job.id.clone());
                            let already_logged = self.notices.recent().any(|entry| {
                                entry.notice.key.as_ref() == Some(&key)
                                    && entry.notice.message == failure.notice.message
                            });
                            let reported = self.startup_gate.reported_notice();
                            let already_reported = reported
                                == Some(failure.notice.message.as_str())
                                || failure
                                    .raw_startup_notice
                                    .as_deref()
                                    .is_some_and(|raw| reported == Some(raw));
                            // This window has already said the same thing.
                            if !already_logged && !already_reported {
                                self.status = Some(failure.notice.with_key(key));
                            }
                        } else if job.phase == UpdatePhase::Complete {
                            let key = NoticeKey::UpdateVerification(job.id.clone());
                            let rechecked = self.resolve_startup_recheck(&job.id);
                            let transitioned = rechecked
                                || self.update_ui.job.as_ref().is_some_and(|shown| {
                                    shown.id == job.id && shown.phase != UpdatePhase::Complete
                                });
                            if transitioned {
                                self.resolve_notice(key);
                                let (complete_notice, record) =
                                    notice::present_update_complete(&job);
                                if let Some(record) = record {
                                    self.remember_update_notice_record(&job.id, record);
                                } else {
                                    self.update_ui.notice_records.remove(&job.id);
                                }
                                self.notices.record(complete_notice);
                            } else if self.notices.recent().any(|entry| {
                                entry.notice.key.as_ref() == Some(&key)
                                    && entry.notice.severity != NoticeSeverity::Success
                            }) {
                                self.resolve_notice(key);
                            }
                        }
                        // A review set aside returns by itself once nothing
                        // blocks the update, and never outlives its job.
                        if self.update_ui.set_aside.as_ref() != Some(&job.id)
                            || job.active_confirmation().is_none_or(|confirmation| {
                                !confirmation
                                    .preview
                                    .daemon
                                    .as_ref()
                                    .is_some_and(|daemon| daemon.blocked())
                            })
                        {
                            self.update_ui.set_aside = None;
                        }
                        // A confirmed wait is the header's chip in every
                        // window, never a review over the work.
                        let confirmation = job
                            .active_confirmation()
                            .filter(|_| job.phase == UpdatePhase::AwaitingConfirmation)
                            .filter(|confirmation| {
                                self.update_ui.submitted_confirmation.as_ref()
                                    != Some(&confirmation.nonce)
                                    && self.update_ui.set_aside.is_none()
                            });
                        self.update_ui.review_deferred =
                            confirmation.is_some() && self.other_modal_is_open();
                        self.update_ui.confirmation = confirmation
                            .filter(|_| !self.update_ui.review_deferred)
                            .cloned();
                        let offer = self.offer_update_resume(&job);
                        self.update_ui.job = Some(job);
                        return Task::batch([offer, followup]);
                    }
                    Ok(None) => {
                        self.update_ui.review_deferred = false;
                        self.update_ui.poll_retry = self.update_ui.updating();
                        if !self.update_ui.poll_retry {
                            if self.update_ui.job.take().is_some() {
                                self.update_ui.error = None;
                            }
                        } else if let Some(job) = &mut self.update_ui.job {
                            job.confirmation = None;
                        }
                        self.update_ui.confirmation = None;
                        if self.update_ui.poll_retry && expected_job.is_some() {
                            self.update_ui.error = Some("Update status is unavailable".into());
                        }
                    }
                    Err(error) => {
                        self.update_ui.review_deferred = false;
                        self.update_ui.poll_retry = true;
                        if let Some(job) = &mut self.update_ui.job {
                            job.confirmation = None;
                        }
                        self.update_ui.confirmation = None;
                        self.update_ui.error = Some(error);
                    }
                }
                followup
            }
            Action::InspectInstallation => {
                if !self.update_ui.watch_installation
                    || self.update_ui.inspecting
                    || self.update_ui.restarting
                    || self.update_ui.updating()
                    // A release update owns the same launch fence and reopens
                    // the windows itself when it finishes.
                    || crate::instance::update_in_progress()
                {
                    return Task::none();
                }
                self.update_ui.inspecting = true;
                cosmic::task::future(async {
                    let installed = tokio::task::spawn_blocking(crate::update::superseding_ui)
                        .await
                        .unwrap_or(None);
                    Message::UpdateUi(Action::InstallationInspected(installed))
                })
            }
            Action::InstallationInspected(installed) => {
                self.update_ui.inspecting = false;
                if !self.update_ui.restarting && !self.update_ui.updating() {
                    self.update_ui.superseded = installed;
                }
                Task::none()
            }
            Action::Restart => {
                let Some(installed) = self.update_ui.superseded.clone() else {
                    return Task::none();
                };
                // Unsaved editor work, an open dialog or a running worktree
                // operation all outrank the restart: the control keeps naming
                // the reason, and the next inspection retries once it clears.
                if self.update_ui.restarting
                    || self.update_ui.updating()
                    || self.window_update_blocker().is_some()
                {
                    return Task::none();
                }
                self.update_ui.restarting = true;
                self.update_ui.error = None;
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::update::apply_installed(&installed)
                            .map_err(|error| error.to_string())
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                    Message::UpdateUi(Action::Applied(result.map(Box::new)))
                })
            }
        }
    }
}

#[cfg(test)]
pub(in crate::app) mod tests {
    use super::*;

    #[test]
    fn a_source_build_never_schedules_installation_inspection() {
        // The test binary runs from target/, like any source build.
        assert!(!crate::update::runs_from_installation());
        assert!(
            !crate::instance::update_in_progress(),
            "an update in progress would also keep inspection off"
        );
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.update_ui = State::new();
        app.settings.check_for_updates = false;
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        for focused in [true, false, true] {
            drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
                main, focused,
            ))));
            assert_eq!(app.update_subscription().units(), 0);
            assert!(!app.update_ui.watch_installation);
            assert!(!app.update_ui.inspecting);
        }
        drop(app.update_update_ui(Action::InspectInstallation));
        assert!(
            !app.update_ui.inspecting,
            "a source build has no installation to inspect"
        );
        // Only the installation gate held it back.
        app.update_ui.watch_installation = true;
        drop(app.update_update_ui(Action::InspectInstallation));
        assert!(app.update_ui.inspecting);
    }

    #[test]
    fn an_installed_window_inspects_while_focused_and_when_focus_or_the_daemon_changes() {
        assert!(
            !crate::instance::update_in_progress(),
            "an update in progress would keep inspection off"
        );
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.check_for_updates = false;
        app.update_ui.watch_installation = true;
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        app.refresh_ui.focused = true;
        let worker = usize::from(crate::instance::NAME != "development");
        assert_eq!(app.update_subscription().units(), worker + 1);
        let inspected = |app: &mut Cagents| {
            let started = app.update_ui.inspecting;
            drop(app.update_update_ui(Action::InstallationInspected(None)));
            started
        };
        for (window, focused) in [(window::Id::unique(), true), (main, true), (main, false)] {
            drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
                window, focused,
            ))));
            assert!(!inspected(&mut app));
        }
        assert_eq!(
            app.update_subscription().units(),
            worker,
            "an unfocused window keeps noticing newly started jobs without polling its installation"
        );
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
        assert!(inspected(&mut app), "regaining focus inspects at once");

        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(!inspected(&mut app), "an unchanged daemon is no news");
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::now(),
            },
        )));
        assert!(
            inspected(&mut app),
            "a daemon an install restarted is inspected without waiting for a tick"
        );
    }

    /// A stopped update's message is usually the windows' own reports, which
    /// each window has already shown; only something it has not said is new.
    #[test]
    fn a_failed_update_does_not_repeat_what_this_window_reported() {
        let report = "2 saved panes are waiting for the shared workspace: \u{201c}A\u{201d}, \u{201c}B\u{201d}.";
        for (message, shown) in [
            (
                format!(
                    "primary: recovery-incomplete: {report}; window-2: recovery-incomplete: {report}"
                ),
                false,
            ),
            ("installed daemon startup failed".to_owned(), true),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.startup_gate = crate::app::startup_gate::State::fixture_reported_saying(report);
            let job = UpdateJob {
                id: "stopped".into(),
                version: "0.1.3+local.new".into(),
                phase: UpdatePhase::Failed,
                message,
                log_path: "/nonexistent/update.log".into(),
                confirmation: None,
                refusal: None,
                in_flight: Vec::new(),
                recorded_by: None,
            };
            app.update_ui.job = Some(job.clone());
            app.status = None;
            drop(app.update_update_ui(Action::Polled(
                Some("stopped".into()),
                Ok(Some(Box::new(job))),
            )));
            assert_eq!(app.status.is_some(), shown, "{:?}", app.status);
            assert!(app.update_ui.error.is_some());
        }
    }

    #[test]
    fn a_completed_update_shows_success_and_keeps_the_pane_notice() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let pane = TransientNotice::warning("Gemini could not reconnect.");
        app.status = Some(pane.clone());
        let mut job = UpdateJob {
            id: "updated".into(),
            version: "0.2.3".into(),
            phase: UpdatePhase::Installing,
            message: "Installing".into(),
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        app.update_ui.job = Some(job.clone());
        job.phase = UpdatePhase::Complete;
        job.message =
            "Update installed; saved windows reopened\n\nGemini could not reconnect.".into();
        for _ in 0..2 {
            drop(app.update_update_ui(Action::Polled(
                Some(job.id.clone()),
                Ok(Some(Box::new(job.clone()))),
            )));
        }
        assert_eq!(app.status, Some(pane));
        let [entry] = app.notices.entries.make_contiguous() else {
            panic!("expected one completion notice");
        };
        assert_eq!(entry.notice.message, "Updated to cagents 0.2.3");
        assert_eq!(entry.notice.details.as_deref(), Some(job.message.as_str()));
        assert_eq!(entry.repeats, 1);
        assert!(app.update_ui.error.is_none());
    }

    #[test]
    fn about_keeps_the_rollback_failure_until_a_later_release_is_available() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let rollback = "cagents 9.1.1 could not start, so cagents 9.1.0 was put back and your windows reopened with it.";
        let job = UpdateJob {
            id: "rolled-back".into(),
            version: "9.1.1".into(),
            phase: UpdatePhase::Failed,
            message: rollback.into(),
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        drop(app.update_update_ui(Action::Polled(None, Ok(Some(Box::new(job))))));
        // A manual check clears the transient header error before it runs.
        app.update_ui.error = None;
        drop(
            app.update_update_ui(Action::Checked(Ok(UpdateState::Current {
                version: "9.1.0".into(),
            }))),
        );
        let summary = app.summarize_updates(false);
        assert_eq!(summary.status, rollback.trim_end_matches('.'));
        assert!(summary.failed);
        assert!(summary.available.is_none());
        assert!(summary.can_check);

        let digest = [0u8; 32];
        let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
        let release = serde_json::from_value(serde_json::json!({
            "version": "9.1.2",
            "url": "https://example.invalid/release",
            "metadata": digest,
            "archive": asset("cagents.tar.gz"),
            "checksums": asset("SHA256SUMS"),
            "installer": asset("install.sh"),
        }))
        .unwrap();
        drop(app.update_update_ui(Action::Checked(Ok(UpdateState::Available { release }))));
        let summary = app.summarize_updates(false);
        assert_eq!(summary.status, "cagents 9.1.2 is available");
        assert!(!summary.failed);
        assert_eq!(summary.available.unwrap().0, "9.1.2");

        // An external installation can leave the failed job on disk.
        for installed in ["9.1.1+local.abc", "9.1.10"] {
            drop(
                app.update_update_ui(Action::Checked(Ok(UpdateState::Current {
                    version: installed.into(),
                }))),
            );
            let summary = app.summarize_updates(false);
            assert_eq!(summary.status, "cagents is up to date", "{installed}");
            assert!(!summary.failed, "{installed}");
            assert!(summary.available.is_none(), "{installed}");
        }
    }

    /// A window reopened by an older worker can first read that worker's
    /// failure while it still verifies this build. The update reports it as
    /// finishing, so the window keeps asking until the verdict is in.
    #[test]
    fn a_reopened_window_waits_out_an_older_workers_verification() {
        let finishing = UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "0.2.4".into(),
            phase: UpdatePhase::Installing,
            message: "Finishing the update".into(),
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        let open = || {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            drop(app.update_update_ui(Action::Polled(None, Ok(Some(Box::new(finishing.clone()))))));
            assert!(app.update_ui.updating(), "the window keeps polling");
            assert!(app.update_ui.error.is_none());
            assert!(app.status.is_none(), "no failure is said while it finishes");
            for _ in 0..3 {
                drop(app.update_update_ui(Action::Polled(
                    Some(finishing.id.clone()),
                    Ok(Some(Box::new(finishing.clone()))),
                )));
            }
            assert!(app.update_ui.updating());
            app
        };

        // The target's verifier proved the service: the window says so.
        let mut app = open();
        let mut completed = finishing.clone();
        completed.phase = UpdatePhase::Complete;
        completed.message = "Update installed; saved windows reopened".into();
        drop(app.update_update_ui(Action::Polled(
            Some(finishing.id.clone()),
            Ok(Some(Box::new(completed))),
        )));
        assert!(!app.update_ui.updating());
        assert!(app.update_ui.error.is_none());
        let [entry] = app.notices.entries.make_contiguous() else {
            panic!("expected one completion notice");
        };
        assert_eq!(entry.notice.message, "Updated to cagents 0.2.4");

        // The verification never settled: the recorded failure is shown.
        let mut app = open();
        let mut failed = finishing.clone();
        failed.phase = UpdatePhase::Failed;
        failed.message = "Fresh readiness verification is pending".into();
        drop(app.update_update_ui(Action::Polled(
            Some(finishing.id.clone()),
            Ok(Some(Box::new(failed))),
        )));
        assert!(!app.update_ui.updating());
        assert!(app.update_ui.error.is_some());
        assert!(app.status.is_some());
        assert!(app.notices.entries.is_empty());
    }

    /// A refusal names what held the update back, once, and the header keeps
    /// reading as a refusal rather than a failure or a cancelled download.
    #[test]
    fn a_refused_update_shows_its_reasons_not_a_cancellation() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let refusal = crate::update::impact::Refusal {
            sessions: vec![crate::update::impact::RefusedSession {
                title: "Claude".into(),
                reason: crate::update::impact::STOPPED_WITH_UNSETTLED_WORK.into(),
            }],
            blockers: Vec::new(),
            expired: false,
        };
        let job = UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "9.8.7".into(),
            phase: UpdatePhase::Failed,
            message: refusal.message(),
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: Some(refusal.clone()),
            in_flight: Vec::new(),
            recorded_by: None,
        };
        let reason = "Claude: Its provider stopped but may still hold unfinished work. \
                      Close this conversation to release it.";
        // A window opened after the refusal finds it in the header, without
        // the reasons raised again at every launch.
        drop(app.update_update_ui(Action::Polled(None, Ok(Some(Box::new(job.clone()))))));
        assert!(app.status.is_none());
        assert_eq!(
            app.update_ui.problem().unwrap().0,
            "Update not installed: 1 session needs attention. Check again"
        );
        // Hovering the header names each conversation and why.
        assert_eq!(
            app.update_ui.held_back(),
            Some(format!("Held back at that attempt by:\n{reason}"))
        );
        // Where a newer installed build outranks that warning, the header
        // still says which update was stopped and why.
        assert_eq!(
            app.update_ui.superseded_refusal(),
            Some(format!(
                "Switching to 9.8.7 was stopped: 1 session needs attention. \
                 Reopening windows asks again.\n\
                 Held back at that attempt by:\n{reason}"
            ))
        );
        // With a release on offer, the way on is to retry it.
        let digest = [0u8; 32];
        let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
        let release = serde_json::from_value(serde_json::json!({
            "version": "9.8.7",
            "url": "https://example.invalid/release",
            "metadata": digest,
            "archive": asset("cagents.tar.zst"),
            "checksums": asset("SHA256SUMS"),
            "installer": asset("install.sh"),
        }))
        .unwrap();
        app.update_ui.result = Some(UpdateState::Available { release });
        let (label, action) = app.update_ui.problem().unwrap();
        assert_eq!(
            label,
            "Update not installed: 1 session needs attention. Retry update to 9.8.7"
        );
        assert!(matches!(action, Action::Apply));
        app.update_ui.result = None;
        // A window watching the review end says why, once.
        let mut reviewing = job.clone();
        reviewing.phase = UpdatePhase::AwaitingConfirmation;
        reviewing.refusal = None;
        app.update_ui.job = Some(reviewing);
        app.update_ui.error = None;
        drop(app.update_update_ui(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job.clone()))),
        )));
        let notice = app.status.take().expect("the refusal is reported");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "Update not installed: 1 session needs attention."
        );
        assert_eq!(notice.details.as_deref(), Some(reason));
        // The next check finds the same record: the header keeps it, but the
        // reasons are not raised again.
        drop(app.update_update_ui(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job.clone()))),
        )));
        assert!(app.status.is_none());
        assert!(app.has_update_control());
        // A window that predates the refusal field reads the same record as
        // a failure, still with every reason.
        let earlier = startup_gate::update_failure(&job.message);
        assert_eq!(
            earlier.summary,
            "Update not installed: 1 session needs attention"
        );
        assert_eq!(
            earlier.notice.details.as_deref(),
            Some(reason.trim_end_matches('.'))
        );
        // A failure that follows is still worded as one.
        app.update_ui.error = Some("Could not start update".into());
        assert_eq!(
            app.update_ui.problem().unwrap().0,
            "Update failed: Could not start update. Check again"
        );
    }

    #[test]
    fn a_reconciled_historical_failure_clears_the_live_warning() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.update_ui.job = Some(UpdateJob {
            id: "historical-failure".into(),
            version: "0.1.3+local.old".into(),
            phase: UpdatePhase::Failed,
            message: "installed daemon startup failed".into(),
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        });
        app.update_ui.error = Some("installed daemon startup failed".into());
        drop(app.update_update_ui(Action::Polled(Some("historical-failure".into()), Ok(None))));
        assert!(app.update_ui.job.is_none());
        assert!(app.update_ui.error.is_none());
        assert!(!app.update_ui.poll_retry);
        assert!(!app.has_update_control());
    }

    #[test]
    fn an_update_that_failed_before_creating_a_job_keeps_its_warning() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.update_update_ui(Action::Applied(Err("Could not start update".into()))));
        drop(app.update_update_ui(Action::Polled(None, Ok(None))));
        assert_eq!(
            app.update_ui.error.as_deref(),
            Some("Could not start update")
        );
    }

    #[test]
    fn a_background_check_that_cannot_connect_stays_quiet_and_backs_off() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.update_ui.checking = true;
        drop(app.update_update_ui(Action::Checked(Err("network is unreachable".into()))));
        // Nothing was being updated, so nothing "failed" in the header.
        assert!(app.update_ui.error.is_none());
        assert!(app.update_ui.check_error.is_none());
        assert!(!app.has_update_control());
        assert_eq!(app.update_ui.check_failures, 1);
        // The About page says when the backed-off retry runs, not the
        // six-hour cadence it will return to.
        app.settings.check_for_updates = true;
        assert_eq!(
            app.summarize_updates(false).detail,
            "Could not reach the release server; retrying in about 2 minutes."
        );
        assert_eq!(next_check_label(0), "Checks again every six hours.");
        assert_eq!(
            next_check_label(7),
            "Could not reach the release server; retrying in about 2 hours."
        );
        assert_eq!(next_check_label(40), "Checks again every six hours.");
        assert_eq!(background_check_interval(1), FIRST_CHECK_RETRY);
        assert_eq!(background_check_interval(2), FIRST_CHECK_RETRY * 2);
        assert_eq!(background_check_interval(40), CHECK_INTERVAL);
        assert_eq!(background_check_interval(0), CHECK_INTERVAL);

        // A check the user asked for says why it failed, where they asked.
        app.update_ui.checking = true;
        app.status = None;
        app.update_ui.check_origin = CheckOrigin::Person;
        drop(app.update_update_ui(Action::Checked(Err("network is unreachable".into()))));
        assert!(app.update_ui.check_error.is_some());
        // The header control that sent it is gone, so a notice says why.
        assert!(app.status.is_some());
        assert!(app.summarize_updates(false).failed);
        assert_eq!(app.update_ui.check_origin, CheckOrigin::Background);

        // Success clears both the failure and the backoff.
        app.update_ui.checking = true;
        drop(
            app.update_update_ui(Action::Checked(Ok(UpdateState::Unsupported {
                reason: "fixture".into(),
            }))),
        );
        assert_eq!(app.update_ui.check_failures, 0);
        assert!(app.update_ui.check_error.is_none());
        assert!(app.update_ui.last_checked.is_some());
    }

    #[test]
    fn a_release_installed_by_its_installer_offers_its_command() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let digest = [0u8; 32];
        let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
        let release = serde_json::from_value(serde_json::json!({
            "version": "9.8.7",
            "url": "https://example.invalid/release",
            "metadata": digest,
            "archive": asset("cagents.tar.gz"),
            "checksums": asset("SHA256SUMS-macos"),
            "installer": asset("install-macos.sh"),
        }))
        .unwrap();
        let command =
            "curl -fsSL https://example.invalid/install-macos.sh | sh -s -- --version 9.8.7";
        app.update_ui.checking = true;
        drop(
            app.update_update_ui(Action::Checked(Ok(UpdateState::InstallerAvailable {
                release,
                command: command.into(),
            }))),
        );
        let summary = app.summarize_updates(false);
        assert_eq!(
            summary.status,
            "cagents 9.8.7 is available. Copy the installer command and run it in \
             Terminal; it explains how to stop cagents first."
        );
        // Nothing in this window applies it, so nothing waits on a job.
        assert!(summary.available.is_none());
        assert!(summary.apply_blocker.is_none());
        assert_eq!(
            summary.installer,
            Some(("https://example.invalid/release".into(), command.into()))
        );
        app.status = None;
        drop(app.update_update_ui(Action::CopyInstallerCommand));
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some("Copied the installer command")
        );
        // Without such a release there is nothing to copy.
        app.status = None;
        app.update_ui.result = None;
        drop(app.update_update_ui(Action::CopyInstallerCommand));
        assert!(app.status.is_none());
    }

    #[test]
    fn about_checks_by_itself_and_offers_a_button_only_to_recover_or_when_off() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.check_for_updates = true;
        assert!(app.about_check_due(), "never checked");
        app.update_ui.last_attempt = Some(std::time::Instant::now());
        assert!(!app.about_check_due(), "a fresh check is not repeated");
        app.update_ui.last_attempt =
            std::time::Instant::now().checked_sub(ABOUT_STALE + Duration::from_secs(1));
        assert!(app.update_ui.last_attempt.is_some());
        assert!(app.about_check_due(), "an old check is");

        // Starting offline is no failure: background retries stay quiet.
        app.update_ui.check_failures = 1;
        let summary = app.summarize_updates(false);
        assert_eq!(summary.status, "Not checked yet");
        assert!(!summary.failed);
        assert_eq!(summary.check_label, Some("Try again"));
        app.update_ui.check_failures = 0;

        app.update_ui.result = Some(UpdateState::Current {
            version: "9.1.0".into(),
        });
        app.update_ui.last_checked = Some(std::time::SystemTime::now());
        let summary = app.summarize_updates(false);
        assert_eq!(summary.status, "cagents is up to date");
        assert_eq!(summary.check_label, None, "current, so nothing to press");

        // A failed check after a good one says so, not "up to date".
        app.update_ui.check_failures = 1;
        let summary = app.summarize_updates(false);
        assert_eq!(summary.status, "Could not check for updates");
        assert!(summary.failed);
        assert!(summary.detail.starts_with("Last successful check"));
        assert_eq!(summary.check_label, Some("Try again"));
        app.update_ui.checking = true;
        assert_eq!(
            app.summarize_updates(false).check_label,
            None,
            "nothing to press while a check runs"
        );
        app.update_ui.checking = false;
        app.update_ui.check_failures = 0;

        // A check About ran that fails shows there, and leaves the
        // background check's backoff alone.
        app.update_ui.checking = true;
        app.update_ui.check_origin = CheckOrigin::About;
        drop(app.update_update_ui(Action::Checked(Err("network is unreachable".into()))));
        assert_eq!(app.update_ui.check_failures, 0);
        assert!(app.update_ui.check_error.is_some());
        assert_eq!(app.summarize_updates(false).check_label, Some("Try again"));
        app.update_ui.check_error = None;

        // A failed update is recovered from its log; checking changes nothing.
        let mut failed = awaiting_confirmation();
        failed.version = "9.2.0".into();
        failed.phase = UpdatePhase::Failed;
        failed.confirmation = None;
        app.update_ui.job = Some(failed);
        let summary = app.summarize_updates(false);
        assert!(summary.failed);
        assert!(summary.open_log);
        assert_eq!(summary.check_label, None);
        app.update_ui.job = None;

        app.settings.check_for_updates = false;
        assert!(!app.about_check_due(), "off means only on request");
        assert_eq!(
            app.summarize_updates(false).check_label,
            Some("Check for updates")
        );
    }

    #[test]
    fn automatic_checks_can_be_turned_off() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.check_for_updates = false;
        drop(app.update_update_ui(Action::Check));
        assert!(!app.update_ui.checking);
        assert_eq!(
            app.summarize_updates(false).detail,
            "Automatic checks are off."
        );
    }

    #[test]
    fn check_times_read_as_elapsed_time() {
        let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let ago = |seconds| elapsed_label(now - Duration::from_secs(seconds), now);
        assert_eq!(ago(5), "just now");
        assert_eq!(ago(60), "1 min ago");
        assert_eq!(ago(3 * 3_600 + 5), "3 hours ago");
    }

    /// A verified update waiting for the person to confirm it, as a poll
    /// reports it once its review is ready.
    pub(in crate::app) fn awaiting_confirmation() -> UpdateJob {
        UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "new".into(),
            phase: UpdatePhase::AwaitingConfirmation,
            message: "Ready".into(),
            log_path: "/fixture/update.log".into(),
            confirmation: Some(crate::update::UpdateConfirmation {
                terminal_command: None,
                stop: None,
                nonce: uuid::Uuid::new_v4().to_string(),
                preview: crate::update::impact::Preview {
                    from_version: String::new(),
                    windows: 0,
                    stopped: Vec::new(),
                    stopped_windows: Vec::new(),
                    labels: Default::default(),
                    editors: Vec::new(),
                    candidate: crate::update::impact::Candidate {
                        version: "new".into(),
                        protocol: 32,
                        digest: "verified".into(),
                    },
                    replaces_daemon: false,
                    daemon: None,
                },
                expires_at_unix_ms: u64::MAX,
            }),
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        }
    }

    /// Starts the update `job` describes, as Update does, and returns the
    /// poll that brings its review up.
    pub(in crate::app) fn review_ready(app: &mut Cagents, job: UpdateJob) -> Message {
        let mut started = job.clone();
        started.phase = UpdatePhase::Starting;
        started.confirmation = None;
        drop(app.update_update_ui(Action::Applied(Ok(Box::new(started)))));
        Message::UpdateUi(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job))),
        ))
    }

    /// The review takes the keyboard when it comes up, from a poll or from
    /// the header control that reopens it, and keeps the focus the person
    /// gave it while later polls refresh it.
    #[test]
    fn the_update_review_takes_the_keyboard_once_as_it_comes_up() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let job = awaiting_confirmation();
        let poll = review_ready(&mut app, job.clone());
        let opening = app.update(poll);
        fn dialog(app: &Cagents) -> Element<'_, Message> {
            cosmic::Application::dialog(app).expect("the review is up")
        }
        assert_eq!(
            crate::app::tests::focused_element(dialog(&app), opening),
            Some(cancel_id()),
            "it opens on Cancel"
        );
        let refresh = app.update(Message::UpdateUi(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job.clone()))),
        )));
        assert_eq!(
            crate::app::tests::focused_element(dialog(&app), refresh),
            None,
            "a poll refreshing the open review moves nothing"
        );
        // Looking at a session the review names sets it aside, as
        // `Action::ShowSession` does; the header control brings it back.
        app.update_ui.set_aside = Some(job.id.clone());
        app.update_ui.confirmation = None;
        let reopening = app.update(Message::UpdateUi(Action::ReviewJob));
        assert_eq!(
            crate::app::tests::focused_element(dialog(&app), reopening),
            Some(cancel_id()),
            "reopening it from the header opens on Cancel again"
        );
    }

    #[test]
    fn closing_the_dialog_that_deferred_an_update_review_reads_the_latest_job() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let job = awaiting_confirmation();
        let poll = review_ready(&mut app, job.clone());
        app.device_ui.open = true;
        drop(app.update(poll));
        assert!(app.update_ui.review_deferred);
        assert!(app.update_ui.confirmation.is_none());
        assert!(!app.update_ui.polling);

        drop(app.update(Message::Device(device_ui::Action::Close)));
        assert!(!app.update_ui.review_deferred);
        assert!(app.update_ui.polling);
        assert!(app.update_ui.confirmation.is_none());

        drop(app.update(Message::UpdateUi(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job))),
        ))));
        assert!(app.update_ui.confirmation.is_some());
    }

    #[test]
    fn transient_status_failure_keeps_observing_and_revokes_stale_confirmation() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let job = awaiting_confirmation();
        let confirmation = job.confirmation.clone().unwrap();
        app.update_ui.job = Some(job.clone());
        app.update_ui.confirmation = Some(confirmation);
        drop(app.update_update_ui(Action::Polled(
            Some(job.id.clone()),
            Err("temporary read failure".into()),
        )));
        assert!(app.update_ui.poll_retry && app.update_ui.updating());
        assert_eq!(app.update_ui.job.as_ref().unwrap().id, job.id);
        assert!(app.update_ui.confirmation.is_none());
        assert!(app.update_ui.job.as_ref().unwrap().confirmation.is_none());
        drop(app.update_update_ui(Action::ReviewJob));
        assert!(app.update_ui.confirmation.is_none());
        drop(app.update_update_ui(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job))),
        )));
        assert!(!app.update_ui.poll_retry);
        assert!(app.update_ui.error.is_none());
        assert!(app.update_ui.confirmation.is_some());
    }

    fn custom_widget_ids(element: &mut Element<'_, Message>) -> Vec<String> {
        use cosmic::iced::advanced::widget::Tree;
        use iced_accessibility::id::Internal;

        fn walk(tree: &Tree, out: &mut Vec<String>) {
            if let Some(widget::Id(Internal::Custom(_, name))) = &tree.id {
                out.push(name.to_string());
            }
            for child in &tree.children {
                walk(child, out);
            }
        }

        let mut ids = Vec::new();
        walk(&Tree::new(element.as_widget_mut()), &mut ids);
        ids
    }

    fn position(ids: &[String], name: &str) -> Option<usize> {
        ids.iter().position(|id| id == name)
    }

    #[test]
    fn the_update_icon_sits_immediately_right_of_the_alerts() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.update_ui.superseded = Some(PathBuf::from("/nonexistent/current/bin/cagents-ui"));
        let update_only = custom_widget_ids(&mut app.view());
        assert!(
            !update_only.iter().any(|id| id == "chrome.notices"),
            "available updates must not duplicate their toolbar icon in application notices"
        );
        app.notices
            .record(TransientNotice::warning("A saved notice"));
        app.window_width = 1600.0;
        let card = app.workspace.focused().expect("a focused pane");

        // The header keeps the update control beside the alerts whether the
        // pane's inspector is open or closed: the inspector no longer takes
        // the header's controls.
        for open in [true, false] {
            if open {
                app.open_pane_inspector_now(card);
            } else {
                drop(app.set_pane_inspector_open(card, false));
                app.settle_pane_inspectors();
            }
            let ids = custom_widget_ids(&mut app.view());
            assert!(
                !ids.iter().any(|id| id == "update.review"),
                "available updates stay in the toolbar instead of mounting a banner"
            );
            assert_eq!(
                ids.iter()
                    .filter(|id| id.as_str() == "application-update")
                    .count(),
                1,
                "exactly one update icon, inspector open {open}: {ids:?}"
            );
            assert!(
                !ids.iter()
                    .any(|id| id == "command.toggle-context-inspector"),
                "the window-level inspector toggle is gone: {ids:?}"
            );
            let alerts = position(&ids, "chrome.notices").expect("alerts are shown");
            let update = position(&ids, "application-update").expect("update is shown");
            assert!(
                alerts < update,
                "the update icon is right of the alerts, inspector open {open}: {ids:?}"
            );
            let toggle = card_control_id(card, "inspector.toggle").to_string();
            assert_eq!(
                ids.iter().filter(|id| **id == toggle).count(),
                1,
                "the pane mounts its own toggle once, inspector open {open}: {ids:?}"
            );
        }
    }

    #[test]
    fn live_session_confirmation_is_modal_and_cancel_never_starts_an_update() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.update_ui.confirmation = Some(crate::update::UpdateConfirmation {
            terminal_command: None,
            stop: None,
            nonce: uuid::Uuid::new_v4().to_string(),
            preview: crate::update::impact::Preview {
                from_version: String::new(),
                windows: 0,
                stopped: Vec::new(),
                stopped_windows: Vec::new(),
                labels: Default::default(),
                editors: Vec::new(),
                candidate: crate::update::impact::Candidate {
                    version: "9.8.7".into(),
                    protocol: 32,
                    digest: "verified".into(),
                },
                replaces_daemon: false,
                daemon: None,
            },
            expires_at_unix_ms: u64::MAX,
        });
        assert!(app.modal_is_open());
        assert!(!app.update_ui.applying);
        let confirmation = app.update_ui.confirmation.clone();
        drop(app.update_update_ui(Action::ConfirmApply("stale-preview".into())));
        assert!(app.update_ui.confirmation.is_some());
        drop(app.update_update_ui(Action::CancelApply));
        assert!(app.update_ui.confirmation.is_none());
        assert!(!app.modal_is_open());
        assert!(!app.update_ui.applying);
        // Old status files may retain a preview after helper death. A terminal
        // phase is never an actionable confirmation, even for that old shape.
        drop(app.update_update_ui(Action::Polled(
            None,
            Ok(Some(Box::new(UpdateJob {
                id: uuid::Uuid::new_v4().to_string(),
                version: "9.8.7".into(),
                phase: UpdatePhase::Failed,
                message: "Helper exited".into(),
                log_path: "/nonexistent/update.log".into(),
                confirmation,
                refusal: None,
                in_flight: Vec::new(),
                recorded_by: None,
            }))),
        )));
        assert!(app.update_ui.confirmation.is_none());
        assert!(!app.modal_is_open());
        assert_eq!(app.update_ui.error.as_deref(), Some("Helper exited"));
    }

    #[test]
    fn terminal_confirmation_failure_keeps_the_command_in_the_notice_summary() {
        let command = "Stopping live work needs confirmation in a terminal. Run `cagents daemon upgrade --version 9.8.7` from a system terminal outside cagents.";
        let details = "The running terminal service (old) cannot hand these over.\nUpdating stops them:\n\n  build · Release Details: rollout · alpha\n      shell running `cargo test`\n";
        let failure = startup_gate::update_failure(&format!("{command} Details: {details}"));
        assert_eq!(failure.summary, command.trim_end_matches('.'));
        assert_eq!(failure.notice.message, command);
        assert_eq!(failure.notice.details.as_deref(), Some(details));
    }

    #[test]
    fn a_stop_preview_keeps_its_terminal_instructions_and_cannot_submit_confirm() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut confirmation = daemon_preview(Vec::new());
        confirmation.stop = Some(
            serde_json::from_value(serde_json::json!({
                "from_version": "old",
                "items": [],
            }))
            .unwrap(),
        );
        let mut job = awaiting(&confirmation);
        job.message =
            "To update to 9.8.7, run `cagents daemon upgrade --version 9.8.7` in a terminal."
                .into();
        assert_eq!(confirmation_message(&confirmation, Some(&job)), job.message);
        assert_eq!(confirmation_details(&confirmation, Some(&job)), job.message);
        assert_eq!(
            confirmation_message(&confirmation, None),
            "Stopping live work needs confirmation in a terminal."
        );
        app.update_ui.job = Some(job.clone());
        app.update_ui.confirmation = Some(confirmation.clone());
        let ids = custom_widget_ids(&mut app.update_dialog().expect("instructions are shown"));
        assert!(ids.iter().any(|id| id == "update.cancel"));
        drop(app.update_update_ui(Action::ConfirmApply(confirmation.nonce)));
        assert!(app.update_ui.confirmation.is_some());
        assert!(app.update_ui.submitted_confirmation.is_none());
        assert_eq!(app.update_ui.job.as_ref().unwrap().message, job.message);
    }

    pub(in crate::app) fn daemon_preview(
        sessions: Vec<crate::update::impact::SessionImpact>,
    ) -> crate::update::UpdateConfirmation {
        use crate::model::{BootId, HostIncarnation, HostSessionId, HostSessionProof};
        crate::update::UpdateConfirmation {
            terminal_command: None,
            stop: None,
            nonce: uuid::Uuid::new_v4().to_string(),
            preview: crate::update::impact::Preview {
                from_version: String::new(),
                windows: 0,
                stopped: Vec::new(),
                stopped_windows: Vec::new(),
                labels: Default::default(),
                editors: Vec::new(),
                candidate: crate::update::impact::Candidate {
                    version: "9.8.7".into(),
                    protocol: 32,
                    digest: "verified".into(),
                },
                replaces_daemon: true,
                daemon: Some(crate::update::impact::DaemonImpact {
                    capability: crate::terminal_ipc::ShutdownCapability {
                        proof: HostSessionProof {
                            host_session_id: HostSessionId::new("host"),
                            boot_id: BootId::new("boot"),
                            host_incarnation: HostIncarnation::new("daemon"),
                        },
                        token: "token".into(),
                        inventory_generation: 1,
                        live_terminals: sessions.len() as u64,
                        background_subagents: 0,
                        background_identity: String::new(),
                        expires_at_unix_ms: i64::MAX,
                    },
                    policy: crate::update::impact::Policy::WhenIdle,
                    sessions,
                    blockers: Vec::new(),
                }),
            },
            expires_at_unix_ms: u64::MAX,
        }
    }

    pub(in crate::app) fn session(
        title: &str,
        disposition: crate::update::impact::Disposition,
    ) -> crate::update::impact::SessionImpact {
        crate::update::impact::SessionImpact {
            id: crate::model::TerminalId::new(),
            kind: crate::update::impact::SessionKind::NativeChat,
            title: title.into(),
            identity: title.into(),
            disposition,
            reason: format!("Why {title} is {}", disposition.label()).into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        }
    }

    pub(in crate::app) fn awaiting(confirmation: &crate::update::UpdateConfirmation) -> UpdateJob {
        UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "9.8.7".into(),
            phase: UpdatePhase::AwaitingConfirmation,
            message: "Ready".into(),
            log_path: "/fixture/update.log".into(),
            confirmation: Some(confirmation.clone()),
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        }
    }

    #[test]
    fn the_first_review_offers_either_update_decision() {
        use crate::update::impact::{Disposition, SessionCause};

        let mut awaiting_delivery = session("Delivery", Disposition::WaitsForIdle);
        awaiting_delivery.reason = SessionCause::PendingDelivery;
        let mut working = session("Lead", Disposition::WaitsForIdle);
        working.interrupted_subagents.push("child".into());
        let mixed = daemon_preview(vec![working.clone(), awaiting_delivery.clone()]);
        assert_eq!(initial_interruptions(&mixed), None);
        assert_eq!(
            interruption_choice_summary(interruptions_available(&mixed).unwrap()),
            "Updating now interrupts one running conversation and then reopens it. One background agent will stop. Messages already being delivered finish before the update starts."
        );
        assert!(interruptions_available(&daemon_preview(vec![awaiting_delivery])).is_none());
        let confirmation = daemon_preview(vec![working]);
        assert_eq!(
            interruption_choice_summary(initial_interruptions(&confirmation).unwrap()),
            "Updating now interrupts one running conversation and then reopens it. One background agent will stop."
        );

        for (id, now) in [
            (confirm_id(), true),
            (widget::Id::new("update.when-idle"), false),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            let poll = review_ready(&mut app, awaiting(&confirmation));
            drop(app.update(poll));
            let (mut messages, _) = crate::app::dialog_ui::tests::key_control(
                app.update_dialog().unwrap(),
                id,
                crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
            );
            assert_eq!(messages.len(), 1);
            assert!(match (&messages[0], now) {
                (Message::UpdateUi(Action::ConfirmInterrupt(nonce)), true)
                | (Message::UpdateUi(Action::ConfirmApply(nonce)), false) => {
                    nonce == &confirmation.nonce
                }
                _ => false,
            });
            drop(app.update(messages.pop().unwrap()));
            assert!(app.update_ui.confirmation.is_none());
            assert_eq!(
                app.update_ui.submitted_confirmation,
                Some(confirmation.nonce.clone())
            );
        }
    }

    #[test]
    fn paired_terminal_input_offers_no_interruption_choice() {
        use crate::update::impact::Disposition;

        let mut chat = session("Code review", Disposition::Resumes);
        chat.paired_input_pending = true;
        let confirmation = daemon_preview(vec![chat]);
        assert!(initial_interruptions(&confirmation).is_none());
        assert!(interruptions_available(&confirmation).is_none());
        assert!(policy_choice(confirmation.preview.daemon.as_ref().unwrap()).is_none());
        let details = preview_details(&confirmation.preview);
        assert!(
            details.contains("Code review — Waits for input"),
            "{details}"
        );
        assert!(
            details.contains("Input sent to this conversation's terminal"),
            "{details}"
        );
    }

    #[test]
    fn paired_terminal_input_keeps_the_active_turn_visible() {
        use crate::update::impact::{Disposition, Policy};

        let mut chat = session("Code review", Disposition::Interrupted);
        chat.paired_input_pending = true;
        let mut confirmation = daemon_preview(vec![chat]);
        let daemon = confirmation.preview.daemon.as_mut().unwrap();
        daemon.policy = Policy::Interrupt;
        assert!(daemon.settling_terminal_input());
        assert!(policy_choice(daemon).is_some());
        let details = preview_details(&confirmation.preview);
        assert!(
            details.contains("Its current turn is interrupted."),
            "{details}"
        );
        assert!(
            details.contains("Input sent to this conversation's terminal"),
            "{details}"
        );
    }

    #[test]
    fn the_waiting_review_shows_recovery_before_offering_interruption() {
        use crate::update::{
            impact::Disposition,
            source_inspection::{StoppedKind, StoppedPane},
        };
        let ordinary = session("lead", Disposition::WaitsForIdle);
        let paused = session("review", Disposition::WaitsForIdle);
        let mut confirmation = daemon_preview(vec![ordinary, paused.clone()]);
        confirmation.preview.stopped.push(StoppedPane {
            pane: paused.id,
            kind: StoppedKind::Chat,
            label: paused.title,
            reason: "its conversation could not be confirmed".into(),
            recovery: "Reopen its tab after the update.".into(),
        });
        assert!(initial_interruptions(&confirmation).is_none());
        let job = awaiting(&confirmation);
        let wait = IdleWait {
            job: &job,
            confirmation: &confirmation,
        };
        let rows = wait.remaining();
        assert_eq!(rows[0].0, paused.id);
        assert!(rows[0].2.ends_with(
            "Its conversation could not be confirmed. Reopen its tab after the update."
        ));
        assert_eq!(
            interruption_choice_summary(interruptions_available(wait.confirmation).unwrap()),
            "Updating now interrupts 2 running conversations. See the list for any steps to reopen conversations."
        );
    }

    /// A terminal the update waits for is named as one, with what it waits
    /// for and how to end the wait; updating now interrupts no terminal, so
    /// a wait for terminals alone offers no such choice.
    #[test]
    fn a_wait_for_terminal_input_says_so_and_offers_only_cancelling() {
        use crate::update::impact::{Disposition, SessionCause, SessionKind};
        let mut shell = session("zsh", Disposition::WaitsForIdle);
        shell.kind = SessionKind::Terminal;
        shell.reason = SessionCause::TerminalInputSettling;
        let confirmation = daemon_preview(vec![shell.clone()]);
        let mut job = awaiting(&confirmation);
        job.phase = UpdatePhase::WaitingForIdle;
        let wait = IdleWait {
            job: &job,
            confirmation: &confirmation,
        };
        assert_eq!(wait.label(), "1 terminal still delivering input");
        let rows = wait.remaining();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].2.contains("hasn't reached its program yet"),
            "{}",
            rows[0].2
        );
        assert!(interruptions_available(wait.confirmation).is_none());
        assert_eq!(
            waiting_summary(1, 1),
            "It starts as soon as the input sent to this terminal reaches its program."
        );
        let mixed = daemon_preview(vec![session("lead", Disposition::WaitsForIdle), shell]);
        let job = awaiting(&mixed);
        let wait = IdleWait {
            job: &job,
            confirmation: &mixed,
        };
        assert_eq!(
            wait.label(),
            "1 conversation still finishing and 1 terminal still delivering input"
        );
        assert_eq!(
            waiting_summary(2, 1),
            "It starts as soon as 1 conversation finishes its current work and the input sent to 1 terminal reaches its program. Nothing has been interrupted; new messages to the conversations wait and are sent after the update."
        );
        assert_eq!(
            waiting_summary(2, 0),
            "It starts as soon as these 2 conversations finish their current work. Nothing has been interrupted; new messages to them wait and are sent after the update."
        );
    }

    /// After "Update when idle" the review goes away, and the header says the
    /// update is waiting and for how many. Its popover lists who remains,
    /// shrinking as each goes idle, and explains what updating now would
    /// interrupt. Dismissing it leaves the approval in place.
    #[test]
    fn a_confirmed_idle_wait_stays_visible_and_offers_a_way_out() {
        use crate::update::impact::{Disposition, Policy};
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let confirmation = daemon_preview(vec![
            session("lead", Disposition::WaitsForIdle),
            session("ci", Disposition::WaitsForIdle),
            session("notes", Disposition::Resumes),
        ]);
        assert!(waits_for_idle(&confirmation.preview));
        let mut job = awaiting(&confirmation);
        let poll = review_ready(&mut app, job.clone());
        drop(app.update(poll));
        assert!(app.idle_wait().is_none(), "the review speaks for itself");
        drop(app.update_update_ui(Action::ConfirmApply(confirmation.nonce.clone())));
        job.phase = UpdatePhase::WaitingForIdle;
        let poll = |app: &mut Cagents, job: &UpdateJob| {
            drop(app.update(Message::UpdateUi(Action::Polled(
                Some(job.id.clone()),
                Ok(Some(Box::new(job.clone()))),
            ))));
        };
        poll(&mut app, &job);
        assert!(
            app.update_ui.confirmation.is_none(),
            "the confirmed review stays away"
        );
        // Another window, or this one reopened, finds the wait confirmed
        // already: it shows the same chip, not the review over its work.
        let mut other = crate::app::tests::context_inspector_test_app(true);
        let poll_other = review_ready(&mut other, job.clone());
        drop(other.update(poll_other));
        assert!(other.update_ui.confirmation.is_none());
        assert!(!other.modal_is_open());
        assert_eq!(
            other.idle_wait().unwrap().label(),
            "2 conversations still finishing"
        );
        assert_eq!(
            app.idle_wait().unwrap().label(),
            "2 conversations still finishing"
        );
        let ids = custom_widget_ids(&mut app.view());
        assert_eq!(
            ids.iter()
                .filter(|id| id.as_str() == WAITING_CONTROL_ID)
                .count(),
            1,
            "{ids:?}"
        );

        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
        assert!(app.update_popup_is_open());
        assert!(!app.modal_is_open(), "waiting blocks no work");
        assert_eq!(
            app.waiting_focus_ring(),
            [WAITING_CLOSE_ID, WAITING_CANCEL_ID, WAITING_NOW_ID]
        );

        // One finishes its turn: the list shrinks where the person is looking.
        job.confirmation
            .as_mut()
            .unwrap()
            .preview
            .daemon
            .as_mut()
            .unwrap()
            .sessions[0]
            .disposition = Disposition::Resumes;
        poll(&mut app, &job);
        assert!(app.update_popup_is_open());
        let wait = app.idle_wait().unwrap();
        assert_eq!(wait.label(), "1 conversation still finishing");
        assert_eq!(
            wait.remaining()
                .into_iter()
                .map(|(_, title, _)| title)
                .collect::<Vec<_>>(),
            ["ci"]
        );

        drop(other.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
        drop(other.update(Message::ChromeUi(chrome_ui::Action::Close)));
        assert!(!other.update_popup_is_open());
        assert!(other.update_ui.submitted_confirmation.is_none());
        assert!(other.idle_wait().is_some());

        // The button submits the scope shown in the popover directly.
        let (mut messages, _) = crate::app::dialog_ui::tests::key_control(
            app.waiting_popover(&wait),
            widget::Id::new(WAITING_NOW_ID),
            crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
        );
        assert!(matches!(messages.as_slice(),
            [Message::UpdateUi(Action::InterruptWaiting(nonce))] if nonce == &confirmation.nonce
        ));
        drop(app.update(messages.pop().unwrap()));
        assert!(!app.update_popup_is_open());
        assert_eq!(
            app.update_ui.submitted_confirmation.as_ref(),
            Some(&confirmation.nonce)
        );
        assert!(app.update_ui.confirmation.is_none());
        // A stale choice has a notice while the live job stays visible.
        let notice = crate::update::UpdateError::DecisionExpired.to_string();
        drop(app.update_update_ui(Action::Decided {
            job: job.id.clone(),
            nonce: confirmation.nonce.clone(),
            result: Err(notice.clone()),
        }));
        assert_eq!(app.status.as_ref().unwrap().message, notice);
        assert!(app.update_ui.error.is_none());

        // The interruption review that follows updates now: its button
        // doesn't promise a wait, even for a delivery still on its way.
        let mut interrupt = job.confirmation.clone().unwrap();
        interrupt.preview.daemon.as_mut().unwrap().policy = Policy::Interrupt;
        assert!(!waits_for_idle(&interrupt.preview));

        // A wait that moves on takes its popover with it.
        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
        assert!(app.update_popup_is_open());
        job.phase = UpdatePhase::ClosingWindows;
        poll(&mut app, &job);
        assert!(app.idle_wait().is_none());
        assert!(!app.update_popup_is_open());
        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
        assert!(
            !app.update_popup_is_open(),
            "nothing to open once it moved on"
        );
    }

    /// A blocked review offers no update: confirming it from a window would
    /// save and freeze every window only for the worker to refuse it. The
    /// update becomes available by itself once a poll finds nothing holding
    /// it back.
    #[test]
    fn a_blocked_review_offers_the_update_once_nothing_holds_it_back() {
        use crate::update::impact::Disposition;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut blocked = daemon_preview(vec![
            session("Shell · project", Disposition::Continues),
            session("Codex · project", Disposition::Blocked),
        ]);
        blocked.terminal_command = Some("cagents daemon upgrade --version 9.8.7".into());
        let handoff = "If this can't be resolved, cancel this review and run `cagents daemon upgrade --version 9.8.7` from a system terminal outside cagents to review stopping that work.";
        let mut job = awaiting(&blocked);
        let poll = review_ready(&mut app, job.clone());
        drop(app.update(poll));
        fn enter(app: &Cagents) -> Vec<Message> {
            crate::app::dialog_ui::tests::key_control(
                app.update_dialog().expect("the review is up"),
                confirm_id(),
                crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
            )
            .0
        }
        assert!(
            enter(&app).is_empty(),
            "the held-back update can't be pressed"
        );
        drop(app.update_update_ui(Action::ConfirmApply(blocked.nonce.clone())));
        assert!(
            app.update_ui.submitted_confirmation.is_none(),
            "nor confirmed by a stale press"
        );
        assert!(app.update_ui.confirmation.is_some(), "the review stays up");
        assert_eq!(
            terminal_handoff(&blocked).as_deref(),
            Some(handoff),
            "waiting is not the only way on"
        );
        assert!(confirmation_details(&blocked, Some(&job)).ends_with(&format!("\n{handoff}\n")));

        let mut resolved = blocked.clone();
        resolved.preview.daemon.as_mut().unwrap().sessions[1].disposition = Disposition::Continues;
        job.confirmation = Some(resolved.clone());
        drop(app.update(Message::UpdateUi(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job))),
        ))));
        assert!(
            matches!(
                enter(&app).as_slice(),
                [Message::UpdateUi(Action::ConfirmApply(nonce))] if *nonce == resolved.nonce
            ),
            "the update is available once nothing holds it back"
        );
        assert!(
            terminal_handoff(&resolved).is_none(),
            "nor sends the person to a terminal"
        );
    }

    /// Looking at the session that blocks an update must not cost the
    /// verified download, and the review must come back unprompted.
    #[test]
    fn a_review_set_aside_for_a_blocking_session_returns_once_nothing_blocks() {
        use crate::update::impact::Disposition;
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.durable.cards[0].clone();
        let CardKind::Terminal(terminal) = &card.kind else {
            panic!("the fixture opens on a terminal");
        };
        let mut blocking = session("Codex · project", Disposition::Blocked);
        blocking.id = terminal.id;
        let blocked = daemon_preview(vec![
            session("Claude Code · project", Disposition::Resumes),
            blocking.clone(),
        ]);
        let job = awaiting(&blocked);
        app.update_ui.job = Some(job.clone());
        app.update_ui.confirmation = Some(blocked.clone());
        assert!(app.session_card(blocking.id).is_some());
        assert!(
            app.session_card(crate::model::TerminalId::new()).is_none(),
            "a session held by another window offers no way to it here"
        );
        let ids = custom_widget_ids(&mut app.update_dialog().expect("the review is open"));
        assert!(
            ids.iter().any(|id| id == "update.copy"),
            "the whole preview can be copied: {ids:?}"
        );

        drop(app.update_update_ui(Action::ShowSession(blocking.id)));
        assert!(!app.modal_is_open());
        assert!(app.update_ui.updating(), "the update is still pending");
        // The worker republishes the same blocked preview twice a second.
        drop(app.update_update_ui(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job.clone()))),
        )));
        assert!(!app.modal_is_open());

        // The update control asks for the review back.
        drop(app.update_update_ui(Action::ReviewJob));
        assert!(app.modal_is_open());
        drop(app.update_update_ui(Action::ShowSession(blocking.id)));

        // Closing the session changes the preview, and with it the nonce.
        let mut resolved = job.clone();
        resolved.confirmation = Some(daemon_preview(vec![session(
            "Claude Code · project",
            Disposition::Resumes,
        )]));
        drop(app.update_update_ui(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(resolved))),
        )));
        assert!(app.modal_is_open());
        assert!(app.update_ui.set_aside.is_none());
    }

    /// At the minimum 900x600 window with 150% interface scale, a long
    /// review scrolls, and Cancel and the update stay whole and inside the
    /// window.
    #[test]
    fn update_actions_stay_in_reach_at_the_scaled_minimum_window() {
        use crate::update::impact::Disposition;
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let review = daemon_preview(
            (0..12)
                .map(|index| session(&format!("Codex · project {index}"), Disposition::Resumes))
                .collect(),
        );
        app.update_ui.job = Some(awaiting(&review));
        app.update_ui.confirmation = Some(review);
        for id in ["update.cancel", "update.confirm"] {
            let geometry = |window| {
                super::super::dialog_ui::tests::action_geometry(
                    app.update_dialog().unwrap(),
                    window,
                    &widget::Id::new(id),
                )
            };
            let (_, _, _, natural) = geometry(iced::Size::new(1200.0, 900.0));
            let (window, _, _, control) = geometry(iced::Size::new(600.0, 400.0));
            assert!(
                control.height == natural.height
                    && control.y >= 0.0
                    && control.y + control.height <= window.height,
                "{id} must stay whole and inside the window: {control:?}, not {natural:?}"
            );
        }
    }

    #[test]
    fn the_preview_counts_what_blocks_it_and_copies_as_one_text() {
        use crate::update::impact::Disposition;
        let mut confirmation = daemon_preview(vec![
            session("Shell · project", Disposition::Continues),
            session("Codex · project", Disposition::Blocked),
        ]);
        let daemon = confirmation.preview.daemon.as_mut().unwrap();
        assert_eq!(
            attention_summary(daemon).unwrap(),
            "1 session is holding this update back. The update becomes available as soon as this is resolved."
        );
        assert!(policy_choice(daemon).is_none());
        daemon.sessions[1].disposition = Disposition::WaitsForIdle;
        assert!(attention_summary(daemon).is_none());
        assert!(policy_choice(daemon).is_some());
        daemon
            .blockers
            .push("Wait for starting sessions to finish opening.".into());
        assert!(
            attention_summary(daemon)
                .unwrap()
                .starts_with("The terminal service is")
        );
        daemon.sessions[1].disposition = Disposition::Blocked;
        assert!(
            attention_summary(daemon)
                .unwrap()
                .starts_with("1 session and the terminal service are holding this update back.")
        );
        daemon
            .blockers
            .push(crate::update::impact::UNRESOLVED_CHECKPOINT.into());
        assert_eq!(
            attention_summary(daemon).unwrap(),
            "1 session and the terminal service are holding this update back, and waiting will not clear it."
        );
        daemon.blockers.pop();
        daemon.sessions[1].disposition = Disposition::WaitsForIdle;
        let details = preview_details(&confirmation.preview);
        assert!(details.starts_with("Update to 9.8.7\n"));
        assert!(details.contains(
            "Shell · project — Continues\nThe conversation and its running work stay alive.\n"
        ));
        assert!(details.ends_with("Wait for starting sessions to finish opening.\n"));
    }

    #[test]
    fn copied_review_keeps_diagnostics_out_and_preserves_recovery_actions() {
        use crate::update::impact::{Disposition, STOPPED_WITH_UNSETTLED_WORK};
        let raw =
            "Cannot join existing Codex daemon at /run/private.socket: Source transport failed";
        let mut blocked = session("Conversation", Disposition::Blocked);
        blocked.reason = raw.into();
        let mut confirmation = daemon_preview(vec![blocked]);
        let daemon = confirmation.preview.daemon.as_mut().unwrap();
        daemon.blockers.push(raw.into());
        daemon
            .blockers
            .push("Wait for starting sessions to finish opening.".into());

        let details = preview_details(&confirmation.preview);
        for internal in [raw, "/run/", "socket", "daemon", "Source", "transport"] {
            assert!(!details.contains(internal), "{details}");
        }
        assert!(
            details.contains("Let its work finish, then try again"),
            "{details}"
        );
        assert!(details.contains("try the update again"), "{details}");
        assert!(
            details.contains("Wait for starting sessions to finish opening."),
            "{details}"
        );

        confirmation.preview.daemon.as_mut().unwrap().sessions[0].reason =
            STOPPED_WITH_UNSETTLED_WORK.into();
        let details = preview_details(&confirmation.preview);
        assert!(
            details.contains("Close this conversation before updating."),
            "{details}"
        );
    }

    /// The restart saves and closes every window, so it must lose to anything
    /// that would refuse to be saved, and it must run exactly once.
    #[test]
    fn a_superseded_window_reopens_only_when_nothing_holds_it_open() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.update_ui.watch_installation = true;
        let installed = PathBuf::from("/nonexistent/current/bin/cagents-ui");
        app.update_ui.superseded = Some(installed.clone());
        app.settings_reset_confirm = true;

        drop(app.update_update_ui(Action::Restart));
        assert!(
            !app.update_ui.restarting,
            "a window showing a confirmation dialog must not be closed under it"
        );
        assert!(app.has_update_control());

        app.settings_reset_confirm = false;
        drop(app.update_update_ui(Action::Restart));
        assert!(app.update_ui.restarting);

        // A second tick must neither re-spawn the helper nor forget which
        // executable this window is being replaced by.
        drop(app.update_update_ui(Action::InspectInstallation));
        drop(app.update_update_ui(Action::Restart));
        assert_eq!(app.update_ui.superseded, Some(installed));

        drop(app.update_update_ui(Action::Applied(Err("helper unavailable".into()))));
        assert!(
            !app.update_ui.restarting,
            "a helper that never closed this window must not block later attempts"
        );
    }

    fn fixture_release(version: &str) -> crate::update::Release {
        let digest = [0u8; 32];
        let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
        serde_json::from_value(serde_json::json!({
            "version": version,
            "url": format!("https://example.invalid/release/{version}"),
            "metadata": digest,
            "archive": asset("cagents.tar.zst"),
            "checksums": asset("SHA256SUMS"),
            "installer": asset("install.sh"),
        }))
        .unwrap()
    }

    #[test]
    fn clicking_update_refreshes_the_feed_and_falls_back_gracefully_when_offline_or_slow() {
        let cached = fixture_release("0.2.12");
        let newer = fixture_release("0.2.15");
        let older = fixture_release("0.2.10");

        // Newer release discovered on click replaces the stale cached release.
        match resolve_apply_release(
            cached.clone(),
            Ok(UpdateState::Available {
                release: Box::new(newer.clone()),
            }),
        ) {
            ApplyFeedResolution::Apply(selected) => assert_eq!(selected.version, "0.2.15"),
            _ => panic!("expected newer release to be selected"),
        }

        // Offline/error check falls back seamlessly to the already-cached release.
        match resolve_apply_release(cached.clone(), Err("network unreachable".into())) {
            ApplyFeedResolution::Apply(selected) => assert_eq!(selected.version, "0.2.12"),
            _ => panic!("expected cached fallback when offline"),
        }

        // A stale mirror reporting an older version never downgrades below cached.
        match resolve_apply_release(
            cached.clone(),
            Ok(UpdateState::Available {
                release: Box::new(older),
            }),
        ) {
            ApplyFeedResolution::Apply(selected) => assert_eq!(selected.version, "0.2.12"),
            _ => panic!("expected cached release to win over older feed entry"),
        }

        // Already up to date avoids an unnecessary apply.
        assert!(matches!(
            resolve_apply_release(
                cached.clone(),
                Ok(UpdateState::Current {
                    version: "0.2.15".into(),
                })
            ),
            ApplyFeedResolution::AlreadyCurrent { version } if version == "0.2.15"
        ));

        // Bounded refresh returns timeout promptly instead of blocking Apply.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let started = Instant::now();
        let timed_out = runtime.block_on(refresh_feed_bounded(
            Duration::from_millis(25),
            move |_cancel| {
                std::thread::sleep(Duration::from_millis(250));
                Ok(UpdateState::Current {
                    version: "0.2.15".into(),
                })
            },
        ));
        assert_eq!(
            timed_out.err().as_deref(),
            Some("release feed refresh timed out")
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "bounded feed refresh must not block on a slow feed"
        );

        // ApplyRefreshed updates displayed target version & release notes URL seamlessly.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.update_ui.result = Some(UpdateState::Available {
            release: Box::new(cached.clone()),
        });
        app.update_ui.applying = true;
        drop(app.update_update_ui(Action::ApplyRefreshed {
            cached: Box::new(cached.clone()),
            refreshed: Ok(UpdateState::Available {
                release: Box::new(newer.clone()),
            }),
        }));
        assert_eq!(
            app.release_notes_for("0.2.15"),
            Some("https://example.invalid/release/0.2.15")
        );
        assert!(app.update_ui.applying);

        // AlreadyCurrent clears applying and reports up-to-date concisely.
        drop(app.update_update_ui(Action::ApplyRefreshed {
            cached: Box::new(cached),
            refreshed: Ok(UpdateState::Current {
                version: "0.2.15".into(),
            }),
        }));
        assert!(!app.update_ui.applying);
        assert!(matches!(
            app.update_ui.result,
            Some(UpdateState::Current { ref version }) if version == "0.2.15"
        ));
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("already up to date"))
        );
    }

    #[test]
    fn park_idle_confirmation_offers_one_click_action_and_distinguishes_live_blockers() {
        use crate::update::impact::{Disposition, SessionCause, SessionKind};

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut terminal = session("Shell · project", Disposition::Continues);
        terminal.kind = SessionKind::Terminal;
        let mut idle_one = session("Old Codex · repo", Disposition::Blocked);
        idle_one.reason = SessionCause::idle_cannot_carry("stale provider state");
        let mut idle_two = session("Old Claude · repo", Disposition::Blocked);
        idle_two.reason = SessionCause::idle_cannot_carry("provider process exited");

        let mut confirmation = daemon_preview(vec![terminal.clone(), idle_one, idle_two]);
        confirmation.terminal_command = Some("cagents daemon upgrade --version 9.8.7".into());
        let (label, digest) =
            park_idle_offer(&confirmation).expect("park-idle action should be offered");
        assert_eq!(label, "Update anyway (park 2 idle sessions)");
        assert!(
            terminal_handoff(&confirmation).is_none(),
            "parkable idle sessions must not send the user to an external terminal"
        );
        let summary = attention_summary(confirmation.preview.daemon.as_ref().unwrap()).unwrap();
        assert!(
            summary.contains("2 idle conversations cannot be carried"),
            "{summary}"
        );

        let job = awaiting(&confirmation);
        let poll = review_ready(&mut app, job);
        drop(app.update(poll));

        let (messages, _) = crate::app::dialog_ui::tests::key_control(
            app.update_dialog().expect("the review is open"),
            confirm_id(),
            crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
        );
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            &messages[0],
            Message::UpdateUi(Action::ConfirmParkIdle {
                nonce,
                items_digest,
            }) if nonce == &confirmation.nonce && items_digest == &digest
        ));

        // A stale digest is ignored; the matching digest submits the choice.
        drop(app.update_update_ui(Action::ConfirmParkIdle {
            nonce: confirmation.nonce.clone(),
            items_digest: "stale-digest".into(),
        }));
        assert!(app.update_ui.confirmation.is_some());
        assert!(app.update_ui.submitted_confirmation.is_none());

        drop(app.update(messages.into_iter().next().unwrap()));
        assert!(app.update_ui.confirmation.is_none());
        assert_eq!(
            app.update_ui.submitted_confirmation.as_deref(),
            Some(confirmation.nonce.as_str())
        );

        // Once a genuine live blocker is present, park-idle is NOT offered.
        let mut live_blocker = session("Running build", Disposition::Blocked);
        live_blocker.kind = SessionKind::Terminal;
        live_blocker.reason = SessionCause::TerminalCannotCarry;
        confirmation
            .preview
            .daemon
            .as_mut()
            .unwrap()
            .sessions
            .push(live_blocker);
        assert!(park_idle_offer(&confirmation).is_none());
        assert!(terminal_handoff(&confirmation).is_some());
    }

    #[test]
    fn census_and_lineage_dumps_render_as_concise_notices_with_on_demand_disclosure() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let raw_dump = "Update recovery is unverified: 0 of 0 original terminals were verified; \
            missing 0, unexpected 3, changed 0. The ready daemon's identity or inventory differs \
            from the pre-update census; 2 of 5 original native chats have exact issued lineage to \
            the serving owner (3 missing, 1 unexpected). Keep the checkpoint and saved panes. \
            Run `cagents --no-start daemon status` and `cagents --no-start terminal list` before \
            retrying the staged update; do not delete recovery state.";
        let job = UpdateJob {
            id: "census-dump-job".into(),
            version: "0.2.16".into(),
            phase: UpdatePhase::Failed,
            message: raw_dump.into(),
            log_path: PathBuf::from("/tmp/cagents-update-census.log"),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        drop(app.update_update_ui(Action::Polled(None, Ok(Some(Box::new(job.clone()))))));
        let notice = app.status.take().expect("concise update notice recorded");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert!(notice.details.is_none(), "raw dump must not appear inline");
        assert!(
            notice.message.len() <= 160,
            "headline should be compact: {}",
            notice.message
        );
        assert!(
            notice.message.contains("Update to 0.2.16 needs attention"),
            "{}",
            notice.message
        );
        assert!(
            notice
                .message
                .contains("3 saved sessions couldn't be verified"),
            "{}",
            notice.message
        );
        for jargon in [
            "original terminals",
            "exact issued lineage",
            "pre-update census",
            "Keep the checkpoint",
            "--no-start",
        ] {
            assert!(
                !notice.message.contains(jargon),
                "headline leaked internal jargon {jargon:?}: {}",
                notice.message
            );
        }

        // About page summary also stays concise and jargon-free.
        app.update_ui.result = Some(UpdateState::Current {
            version: "0.2.15".into(),
        });
        let about = app.summarize_updates(false);
        assert!(about.failed);
        assert!(
            !about.status.contains("exact issued lineage") && !about.status.contains("--no-start"),
            "About status leaked jargon: {}",
            about.status
        );

        // On-demand disclosure exposes toggle, copy, and log actions in notices.
        app.notices.record(notice);
        let entry_id = app.notices.recent().next().unwrap().id;
        let focus_ids = app.update_notice_focus_ids(entry_id, &job.id);
        assert_eq!(
            focus_ids,
            vec![
                notice::notice_toggle_details_id(entry_id),
                notice::notice_copy_details_id(entry_id),
                notice::notice_open_log_id(entry_id),
            ]
        );
        assert!(!app.update_ui.notice_records[&job.id].details_expanded);
        drop(app.update_update_ui(Action::ToggleNoticeDetails(job.id.clone())));
        assert!(app.update_ui.notice_records[&job.id].details_expanded);
        let report = app.update_ui.notice_records[&job.id].clipboard_report();
        assert!(report.contains("exact issued lineage"));
        assert!(report.contains("/tmp/cagents-update-census.log"));
        drop(app.update_update_ui(Action::CopyNoticeDetails(job.id.clone())));
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some("Copied update details")
        );

        // Verbose completion with unreconnected panes summarizes cleanly and
        // survives subsequent polls without self-deleting.
        let mut complete = job.clone();
        complete.phase = UpdatePhase::Complete;
        complete.message = format!(
            "Update installed; saved windows reopened\n\n3 saved panes could not reconnect. {}",
            "diagnostic line ".repeat(24)
        );
        let (complete_notice, record) = notice::present_update_complete(&complete);
        assert_eq!(
            complete_notice.message,
            "Updated to 0.2.16 — 3 saved panes couldn't reconnect"
        );
        assert!(complete_notice.details.is_none());
        assert!(record.is_some());

        let mut installing = complete.clone();
        installing.phase = UpdatePhase::Installing;
        app.notices.entries.clear();
        app.update_ui.job = Some(installing);
        for _ in 0..2 {
            drop(app.update_update_ui(Action::Polled(
                Some(complete.id.clone()),
                Ok(Some(Box::new(complete.clone()))),
            )));
        }
        assert_eq!(
            app.notices.entries.len(),
            1,
            "subsequent polls of a completed job must not withdraw its verbose completion notice"
        );
        assert_eq!(
            app.notices.entries[0].notice.message,
            "Updated to 0.2.16 — 3 saved panes couldn't reconnect"
        );
        assert!(app.update_ui.notice_records.contains_key(&complete.id));

        // Census dumps with `missing 0` and trailing digits (e.g. version or
        // status code) must not fabricate a missing session count.
        let mut trailing_digits_job = job;
        trailing_digits_job.message = "Update recovery is unverified: 0 of 0 original terminals \
            were verified; missing 0, unexpected 2, changed 0. The ready daemon's identity or \
            inventory differs from the pre-update census for 0.2.16"
            .into();
        let presentation = notice::present_update_failure(&trailing_digits_job);
        assert!(
            !presentation.notice.message.contains("16 saved sessions"),
            "trailing version digits must not be parsed as missing count: {}",
            presentation.notice.message
        );
        assert!(
            presentation
                .notice
                .message
                .contains("saved sessions couldn't be verified"),
            "{}",
            presentation.notice.message
        );
    }
}
