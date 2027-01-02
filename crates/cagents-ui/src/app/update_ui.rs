use super::*;
use crate::model::ChannelId;
use crate::update::{UpdateJob, UpdatePhase, UpdateState, face::Button};
use cagents_ui_settings::{UpdateFace, UpdateSummary};
use cosmic::iced::futures::SinkExt;
use std::{borrow::Cow, collections::BTreeMap};

mod face;
mod notice;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UpdateButtonAction {
    ReviewJob,
    Restart,
    Apply,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct UpdateButtonProps {
    label: String,
    action: Option<UpdateButtonAction>,
    enabled: bool,
}

pub(super) fn build_update_button(props: &UpdateButtonProps) -> Element<'static, Message> {
    let action = props.action.map(|action| {
        Message::UpdateUi(match action {
            UpdateButtonAction::ReviewJob => Action::ReviewJob,
            UpdateButtonAction::Restart => Action::Restart,
            UpdateButtonAction::Apply => Action::Apply,
        })
    });
    crate::ui_controls::icon_button(Icon::Update, props.label.clone())
        .selected(true)
        .on_press_maybe(props.enabled.then_some(action).flatten())
        .id(widget::Id::new("application-update"))
        .into()
}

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
    checking: bool,
    /// Whether the last check that started looked for nightlies too.
    checked_nightlies: bool,
    applying: bool,
    polling: bool,
    poll_again: bool,
    poll_retry: bool,
    listening_for_progress: Option<String>,
    review_deferred: bool,
    /// Why the update waits for this window, as its notice last said.
    awaits_window: Option<Cow<'static, str>>,
    /// Whether this window runs from an installation tree, the only place an
    /// install can leave it behind.
    watch_installation: bool,
    /// Whether the service on this computer gets new versions itself.
    service_gets_versions: bool,
    discovery_watch: usize,
    discovery_watch_failed: bool,
    #[cfg(feature = "development")]
    watch_review_fixture: bool,
    inspecting: bool,
    /// The installed UI executable this window has been left behind by.
    pub(super) superseded: Option<PathBuf>,
    pub(super) restarting: bool,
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
    /// When the last check started on the boot clock, which keeps counting
    /// while the computer sleeps.
    last_attempt_boot: Option<Duration>,
    /// Background checks that failed in a row, which spaces out the next.
    check_failures: u32,
    /// Why the last check the user asked for, or About ran, failed. A
    /// background check's failure is only logged: a laptop that starts
    /// offline has not failed to update anything.
    check_error: Option<String>,
    /// Whether a notice reported `check_error`.
    check_noticed: bool,
    /// What started the check in flight, which decides where its failure
    /// goes.
    check_origin: CheckOrigin,
    /// The failed job, and its words, that this window has reported.
    told_failure: Option<(String, String)>,
    /// The failed job whose report someone put away. It is not brought up
    /// again, here or in another window; the next attempt is another job.
    put_aside: Option<String>,
    /// On-demand diagnostic records for update notices, keyed by update job ID.
    notice_records: BTreeMap<String, notice::UpdateNoticeRecord>,
    /// An update that the background service carries out by itself.
    face: face::Face,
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

/// What a release is called where it is news.
fn called(release: &crate::update::Release) -> String {
    let kind = if release.nightly {
        "Nightly"
    } else {
        "cagents"
    };
    format!("{kind} {}", release.version)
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

/// Why an update choice didn't take.
#[derive(Debug, Clone)]
pub enum ChoiceFailure {
    /// The update moved on; its own sentence says how.
    Superseded(String),
    /// The choice never reached the update, so it can be made again.
    Unsent(String),
}

impl ChoiceFailure {
    fn notice(self) -> TransientNotice {
        match self {
            Self::Superseded(reason) => TransientNotice::warning(Raised::Asked, reason),
            Self::Unsent(cause) => TransientNotice::warning(
                Raised::Asked,
                "Couldn't send your update choice. Try again.",
            )
            .with_cause(cause),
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
        result: Result<(), ChoiceFailure>,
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
    /// A poll that read a failure someone has already put away.
    PolledPutAside(Option<String>, Box<UpdateJob>),
    InspectInstallation,
    InstallationInspected(Option<PathBuf>),
    Restart,
    /// The background service says where updates stand.
    Stands(Box<crate::update::face::Status>),
    /// Has the background service update to this version.
    UpdateTo(String),
    /// Has it go back to this one.
    GoBack(String),
    Answered {
        pressed: Button,
        answer: Result<Option<crate::update::direct::Answer>, String>,
    },
    /// The background service answered a manual request to check again.
    ServiceCheckAsked(Result<(), String>),
    /// The person turned nightlies on or off, and the save of that has ended.
    NightliesChosen,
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

/// Where the keyboard starts in the update's review.
pub(super) fn confirmation_focus() -> widget::Id {
    dialog_ui::Question::InstallUpdate.initial_focus(cancel_id(), confirm_id())
}

/// Opens a release's notes in the system browser.
fn release_notes_button<'a>(url: &str) -> Element<'a, Message> {
    crate::ui_controls::button::quiet("Release notes")
        .on_press(Message::UpdateUi(Action::OpenReleaseNotes(url.to_owned())))
        .into()
}

/// What the update does to the application as a whole.
fn preview_summary(preview: &crate::update::impact::Preview) -> &'static str {
    if preview.replaces_daemon && !preview.stopped.is_empty() {
        "The background service will be replaced. Your windows and tabs will reopen automatically, except those the list says come back paused."
    } else if preview.replaces_daemon {
        "The background service will be replaced. Your windows and tabs will reopen automatically."
    } else {
        "Your windows will reopen with the new build. The background service and its chats and terminals stay running."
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
            ("1 idle chat".to_owned(), "it")
        } else {
            (format!("{count} idle chats"), "them")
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
        (0, false) => "The background service is".to_owned(),
        (1, true) => "1 chat or terminal is".to_owned(),
        (count, true) => format!("{count} chats and terminals are"),
        (1, false) => "1 chat or terminal and the background service are".to_owned(),
        (count, false) => format!("{count} chats and terminals and the background service are"),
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

/// A pane of the review: its name, and what becomes of it.
fn session_heading<'a>(
    name: String,
    label: &'static str,
    tone: design::Tone,
) -> Vec<Element<'a, Message>> {
    vec![
        widget::selectable_text(name)
            .size(design::text_heading())
            .font(design::heading_font())
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .width(Length::Fill)
            .into(),
        crate::ui_controls::badge(label, tone),
    ]
}

fn session_header(heading: Vec<Element<'_, Message>>) -> Element<'_, Message> {
    widget::row::with_children(heading)
        .align_y(Alignment::Center)
        .spacing(space::S)
        .into()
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
        format!("{lead} one running chat")
    } else {
        format!("{lead} {conversations} running chats")
    };
    summary.push_str(match (recovery_needed, conversations) {
        (true, _) => ". See the list for any steps to reopen chats.",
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
    let mut recoveries = preview.recoveries();
    for session in preview.daemon.iter().flat_map(|daemon| &daemon.sessions) {
        let recovery = take_recovery(&mut recoveries, session.id);
        let review = preview.session_review(session);
        let (label, reason) = match recovery {
            Some(recovery) if recovery.paused => (PAUSED, recovery.detail),
            Some(recovery) => (review.label(), recovery.detail),
            None => (review.label(), review.reason),
        };
        details.push_str(&format!(
            "\n{} — {label}\n{reason}\n",
            preview.session_name(session)
        ));
    }
    for recovery in recoveries {
        details.push_str(&format!(
            "\n{} — {PAUSED}\n{}\n",
            recovery.label, recovery.detail
        ));
    }
    for notice in preview
        .daemon
        .as_ref()
        .and_then(crate::update::impact::DaemonImpact::task_wait_notice)
        .into_iter()
        .chain(preview.notices())
    {
        details.push_str(&format!("\n{notice}\n"));
    }
    details
}

/// What becomes of a pane the update leaves for the person to reopen.
const PAUSED: &str = "Comes back paused";

fn take_recovery(
    recoveries: &mut Vec<crate::update::Recovery>,
    id: crate::model::TerminalId,
) -> Option<crate::update::Recovery> {
    let at = recoveries.iter().position(|recovery| recovery.id == id)?;
    Some(recoveries.remove(at))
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
        1 if terminals == 0 => Some("this chat finishes its current work".to_owned()),
        1 => Some("1 chat finishes its current work".to_owned()),
        count if terminals == 0 => Some(format!("these {count} chats finish their current work")),
        count => Some(format!("{count} chats finish their current work")),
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
        _ => "; new messages to the chats wait and are sent after the update",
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
                let name = preview.session_name(session);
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
            service_gets_versions: face::service_gets_versions(),
            #[cfg(feature = "development")]
            watch_review_fixture: crate::update::progress::Changes::has_review_fixture(),
            ..Self::default()
        }
    }

    /// The last update, if it failed or was refused.
    fn failed(&self) -> Option<&UpdateJob> {
        self.job
            .as_ref()
            .filter(|job| job.phase == UpdatePhase::Failed)
    }

    pub(super) fn updating(&self) -> bool {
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

    /// Submits a decision to give the update up. The person knows how that
    /// ends, so nothing says so to them, though what held the update back
    /// leaves the job failed rather than cancelled.
    fn submit_update_cancellation(
        &mut self,
        nonce: String,
        decide: impl FnOnce(&str, &str) -> Result<(), crate::update::UpdateError> + Send + 'static,
    ) -> Task<Message> {
        self.update_ui.put_aside = self.update_ui.job.as_ref().map(|job| job.id.clone());
        self.submit_update_decision(nonce, |id, nonce| {
            decide(id, nonce)?;
            if let Err(error) = crate::update::put_failure_aside(id) {
                tracing::warn!(%error, "could not record that the update was given up");
            }
            Ok(())
        })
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
                        ChoiceFailure::Superseded(error.to_string())
                    }
                    _ => ChoiceFailure::Unsent(error.to_string()),
                })
            })
            .await
            .map_err(|error| ChoiceFailure::Unsent(error.to_string()))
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
                .size(design::text_title())
                .line_height(iced::widget::text::LineHeight::Absolute(
                    design::line_title().into(),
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
        // What this window would refuse the update for comes before why
        // another one did.
        let held_back = self
            .window_update_blocker()
            .map(|reason| format!("This window isn't ready to update. {reason}"))
            .or_else(|| {
                let notice = self.update_ui.job.as_ref()?.review_notice()?;
                Some(notice.to_owned())
            });
        body.extend(held_back.map(notice_warning));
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
        } else {
            let mut recoveries = preview.recoveries();
            let mut blocked = 0;
            if let Some(daemon) = &preview.daemon {
                // Beside the summary: it changes when every row below happens.
                body.extend(daemon.task_wait_notice().map(notice_body));
                body.extend(attention_summary(daemon).map(notice_body));
                // Keep genuine active blockers, then what needs a hand afterwards,
                // before parkable idle sessions and ordinary outcomes.
                let mut sessions: Vec<_> = daemon.sessions.iter().collect();
                sessions.sort_by_key(|session| {
                    (
                        session.disposition != Disposition::Blocked,
                        !recoveries.iter().any(|pane| pane.id == session.id),
                        session.is_parkable_idle(),
                        !session.reason.unconfirmed_agent_run(),
                    )
                });
                for session in sessions {
                    if session.disposition == Disposition::Blocked {
                        blocked += 1;
                    }
                    let recovery = take_recovery(&mut recoveries, session.id);
                    rows.push(self.update_session_row(preview, session, recovery, choosing_when));
                }
            }
            // Panes whose process has ended already, so the daemon has no
            // session to tell of, come before what needs no hand too.
            rows.splice(
                blocked..blocked,
                recoveries.into_iter().map(|pane| {
                    widget::column::with_children(vec![
                        session_header(session_heading(
                            pane.label,
                            PAUSED,
                            design::Tone::Themed(design::warning_color),
                        )),
                        notice_detail(pane.detail),
                    ])
                    .spacing(space::XXS)
                    .into()
                }),
            );
            rows.extend(preview.notices().into_iter().map(notice_body));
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
        recovery: Option<crate::update::Recovery>,
        choosing_when: bool,
    ) -> Element<'a, Message> {
        use crate::update::impact::{Disposition, SessionKind, WaitReason};
        let working = choosing_when
            && session.kind == SessionKind::NativeChat
            && session.disposition == Disposition::WaitsForIdle
            && session.wait_reason() != Some(WaitReason::TerminalInput);
        let review = preview.session_review(session);
        let name = preview.session_name(session);
        let paused = recovery.as_ref().is_some_and(|recovery| recovery.paused);
        let (label, tone) = if paused {
            (PAUSED, design::Tone::Themed(design::warning_color))
        } else {
            let label = if working {
                "Working"
            } else if session.is_parkable_idle() {
                "Can park"
            } else {
                review.label()
            };
            (label, disposition_tone(session.disposition))
        };
        let mut header = session_heading(name.clone(), label, tone);
        if session.disposition == Disposition::Blocked && self.session_card(session.id).is_some() {
            header.push(
                crate::ui_controls::button::secondary("Show")
                    .name(format!("Show {name}"))
                    .on_press(Message::UpdateUi(Action::ShowSession(session.id)))
                    .into(),
            );
        }
        let mut row = widget::column::with_children(vec![session_header(header)]);
        if !working
            || recovery.is_some()
            || !session.interrupted_subagents.is_empty()
            || preview.stopped_commands(session).is_some()
            || review.warns_about_agent_run
            || session.settles_terminal_input()
        {
            row = row.push(notice_detail(
                recovery.map_or(review.reason, |recovery| recovery.detail),
            ));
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

    pub(super) fn window_update_blocker(&self) -> Option<Cow<'static, str>> {
        if self.window_exit.window_close_save.is_some() {
            return Some("Wait for the window to finish saving before updating.".into());
        }

        if self.operation_recovery_pending() {
            return Some(
                "A file change didn't finish. Wait for it, or choose Retry file recovery, before updating this window."
                    .into(),
            );
        }

        if let Some(name) = self.running_worktree_creation() {
            return Some(
                format!(
                    "The worktree {name} is still being made. Wait for it, or cancel it in the sidebar, before updating."
                )
                .into(),
            );
        }

        if self.other_modal_is_open()
            || self.project_ui.deletion_running()
            || self.candidates_selection_ui.deletions_wait()
            || self.channel_ui.deletion_running()
            || self
                .sidebar_model
                .source_control
                .as_ref()
                .is_some_and(|source| source.busy())
            || !self.settings_ui.pending.is_empty()
            || self.chat_ui.transition_pending()
            || self.chat_ui.closing_in_background()
            || self.terminal_closing_in_background()
            || self.chat_closes_held()
        {
            return Some("Finish pending operations and dialogs before updating.".into());
        }
        if let Some(reason) = self.sending_blocker() {
            return Some(reason.into());
        }
        if let Some(reason) = self.parked_chat_update_blocker() {
            return Some(reason.into());
        }
        for (card, runtime) in &self.cards {
            let reason = match runtime {
                // Closing asks about an editor's work by itself, so that isn't
                // among [`CardRuntime::restart_blocker`]'s.
                CardRuntime::Repository(editor) => editor.restart_blocker().or_else(|| {
                    // The next process would show what another window put in
                    // this one's place, or no pane at all.
                    (editor.is_dirty() && self.shared_views.holds_editor(*card))
                        .then_some("Save or discard open editor changes before updating.")
                }),
                _ => self.pane_update_blocker(runtime),
            };
            if let Some(reason) = reason {
                return Some(reason.into());
            }
        }
        pull_request_review::issues::restart_blocker().map(|blocker| {
            pull_request_review::issues::unposted(blocker).map_or(blocker.into(), Into::into)
        })
    }

    /// What keeps this window from the update whose review is asked again.
    /// The review would cover the very thing the person has to deal with, so
    /// this window shows it only once that is done.
    fn renewed_review_awaits_window(&self, job: &UpdateJob) -> Option<Cow<'static, str>> {
        job.review_notice()
            .and_then(|_| self.window_update_blocker())
    }

    pub(super) fn has_update_control(&self) -> bool {
        self.update_ui.face.is_shown()
            || self.update_ui.updating()
            || self.update_ui.superseded.is_some()
            || (!self.service_updates()
                && matches!(self.update_ui.result, Some(UpdateState::Available { .. })))
    }

    pub(super) fn update_subscription(&self) -> Subscription<Message> {
        // An install performed under this window breaks every terminal it owns
        // the moment the daemon restarts, so the window has to notice on its
        // own timescale rather than on the release check's. This needs no
        // instance gate: only an executable inside an installation tree, which
        // a source build never is, watches at all.
        let installation = if self.update_ui.watch_installation && self.refresh_ui.watching() {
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
            let release = if installed && self.checks_by_itself() {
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
                && self.checks_by_itself()
                && self.refresh_ui.watching()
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
        Subscription::batch([progress, installation, self.update_news()])
    }

    /// Whether this window schedules its own periodic background release
    /// checks on a timer that pauses while the computer sleeps.
    pub(super) fn watches_release_checks(&self, installed: bool) -> bool {
        installed && self.checks_by_itself() && !self.update_ui.updating()
    }

    /// Whether a self-managed background release check is due at `now_boot`
    /// after waking from a sleep of `slept`.
    fn update_check_due_at(&self, now_boot: Option<Duration>, slept: Duration) -> bool {
        if !self.checks_by_itself() || self.update_ui.checking || self.update_ui.updating() {
            return false;
        }
        let interval = background_check_interval(self.update_ui.check_failures);
        match (self.update_ui.last_attempt_boot, now_boot) {
            (Some(attempt), Some(now)) => now.saturating_sub(attempt) >= interval,
            _ => self
                .update_ui
                .last_attempt
                .is_none_or(|attempt| attempt.elapsed().saturating_add(slept) >= interval),
        }
    }

    /// Catches up a self-managed release check when the computer slept past
    /// its next scheduled check or retry interval.
    pub(super) fn update_check_computer_woke(&mut self, slept: Duration) -> Task<Message> {
        if !self.update_check_due_at(crate::process::clock::since_boot().ok(), slept) {
            return Task::none();
        }
        self.start_update_check(CheckOrigin::Background)
    }

    /// Whether About coming into view should look for a release: automatic
    /// checks are on and the last attempt is over [`ABOUT_STALE`] old.
    fn about_check_due(&self) -> bool {
        self.about_check_due_at(crate::process::clock::since_boot().ok())
    }

    fn about_check_due_at(&self, now_boot: Option<Duration>) -> bool {
        self.checks_by_itself()
            && (self
                .update_ui
                .last_attempt
                .is_none_or(|attempt| attempt.elapsed() >= ABOUT_STALE)
                || self
                    .update_ui
                    .last_attempt_boot
                    .zip(now_boot)
                    .is_some_and(|(attempt, now)| now.saturating_sub(attempt) >= ABOUT_STALE))
    }

    /// Whether a Settings pane the user can see shows the About page.
    fn about_visible(&self) -> bool {
        self.settings_ui.category == SettingsCategory::About && self.settings_visible()
    }

    /// Whether the user can see the settings.
    pub(super) fn settings_visible(&self) -> bool {
        self.project_page.project().is_none() && self.settings_pane_visible()
    }

    /// Whether the user can see the settings pane, which also shows a
    /// project's page.
    pub(super) fn settings_pane_visible(&self) -> bool {
        self.durable.cards.iter().any(|card| {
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
        if let Some(width) = self.update_ui.face.width() {
            return width;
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
                .size(design::text_body())
                .line_height(iced::widget::text::LineHeight::Absolute(
                    design::line_body().into(),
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
        // Said while there is time to deal with it, as the update asks this
        // window only once the wait is over.
        body.extend(
            self.window_update_blocker().map(|reason| {
                notice_warning(format!("This window isn't ready to update. {reason}"))
            }),
        );
        if !remaining.is_empty() {
            let rows: Vec<Element<'_, Message>> = remaining
                .into_iter()
                .map(|(id, title, reason)| -> Element<'_, Message> {
                    let mut header: Vec<Element<'_, Message>> = vec![
                        widget::text(title)
                            .size(design::text_body())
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
    pub(super) fn waiting_focus_ring(&self) -> Vec<Cow<'static, str>> {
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

    pub(super) fn has_live_update_control(&self) -> bool {
        self.update_ui.face.button().is_some() || self.idle_wait().is_some()
    }

    pub(super) fn update_control(&self) -> Option<Element<'_, Message>> {
        if let Some(control) = self.face_control() {
            return Some(control);
        }
        if let Some(wait) = self.idle_wait() {
            return Some(self.waiting_control(&wait, self.update_popup_is_open()));
        }
        self.update_button_props().as_ref().map(build_update_button)
    }

    /// Owned props for the non-face, non-waiting header update button, used by
    /// the retained workspace chrome header.
    pub(super) fn update_button_props(&self) -> Option<UpdateButtonProps> {
        let state = &self.update_ui;
        let (label, action) = if state.updating() {
            (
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
                    .map(|_| UpdateButtonAction::ReviewJob),
            )
        } else if state.restarting {
            (
                "Saving and reopening windows with the installed build".to_owned(),
                None,
            )
        } else if state.superseded.is_some() {
            (
                "A newer build is installed; reopen windows to use it".to_owned(),
                Some(UpdateButtonAction::Restart),
            )
        } else if let Some(UpdateState::Available { release }) = &state.result
            && !self.service_updates()
        {
            (
                format!(
                    "Update to {} (saves and restarts application windows)",
                    release.version
                ),
                Some(UpdateButtonAction::Apply),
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
            Some(UpdateButtonAction::Apply | UpdateButtonAction::Restart)
        )
        .then(|| self.window_update_blocker())
        .flatten();
        let label = match &blocker {
            Some(reason) => format!("{label} — {reason}"),
            None => label,
        };
        let enabled = !self.modal_is_open() && action.is_some() && blocker.is_none();
        Some(UpdateButtonProps {
            label,
            action,
            enabled,
        })
    }

    fn open_update_log(&mut self, path: &std::path::Path) -> Task<Message> {
        match Url::from_file_path(path) {
            Ok(url) => self.open_external_url(url),
            Err(()) => {
                self.status = Some(TransientNotice::error(
                    Raised::Asked,
                    format!("Could not open the update log at {}", path.display()),
                ));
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
        }
        if std::mem::replace(&mut self.update_ui.checking, true) {
            return Task::none();
        }
        self.update_ui.check_origin = origin;
        self.update_ui.last_attempt = Some(std::time::Instant::now());
        self.update_ui.last_attempt_boot = crate::process::clock::since_boot().ok();
        let nightlies = self.settings.early_updates;
        self.update_ui.checked_nightlies = nightlies;
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::update::check(nightlies, &crate::update::CancellationToken::default())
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
        } else if state.check_error.is_some() {
            ("Could not check for updates".to_owned(), true)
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
                    (format!("{} is available", called(release)), false)
                }
                Some(UpdateState::InstallerAvailable { release, .. }) => (
                    format!(
                        "{} is available. Copy the installer command and run it in Terminal; \
                         it explains how to stop cagents first.",
                        called(release)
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
            // The status says that checks are off.
            _ if quiet => String::new(),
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
        // A failed update has a notice wherever the person is.
        let noticed = failed
            && match &state.check_error {
                Some(_) => state.check_noticed,
                None => failed_job.is_some(),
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
        let can_check = !development && !state.checking && !state.updating();
        UpdateSummary {
            face: self.face_summary(&status, failed, check_label, can_check),
            status,
            failed,
            noticed,
            check_label,
            open_log,
            can_check,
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
    /// later polls refresh it. A review that goes, answered or overtaken,
    /// gives the keyboard back.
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
        self.measure_waiting_chip();
        match (asked, self.update_ui.confirmation.is_some()) {
            // Before `task`, which may show the session a review named.
            (true, false) => Task::batch([self.focus_after_dialog(), task]),
            (false, true) => Task::batch([
                task,
                iced::widget::operation::focus(confirmation_focus()).map(cosmic::Action::App),
            ]),
            _ => task,
        }
    }

    fn measure_waiting_chip(&mut self) {
        let label = self.idle_wait().map(|wait| wait.label());
        if label.as_ref() != self.update_ui.waiting_chip.as_ref().map(|(label, _)| label) {
            self.update_ui.waiting_chip = label.map(|label| {
                let width = super::chrome_ui::measure_tab_title(&label);
                (label, width)
            });
        }
    }

    /// Measures the header's update chips again, in a font that has changed.
    pub(super) fn measure_update_chips_again(&mut self) {
        self.update_ui.face.measure_again();
        self.update_ui.waiting_chip = None;
        self.measure_waiting_chip();
    }

    pub(super) fn resume_deferred_update_review(&mut self, task: Task<Message>) -> Task<Message> {
        if !self.update_ui.review_deferred
            || self.other_modal_is_open()
            || self
                .update_ui
                .job
                .as_ref()
                .is_some_and(|job| self.renewed_review_awaits_window(job).is_some())
        {
            return task;
        }
        self.update_ui.review_deferred = false;
        self.say_update_awaits_window(None);
        Task::batch([task, self.update_update_ui(Action::Poll)])
    }

    /// Says that the update waits for this window because of `reason`, anew
    /// when that changes, or takes it back.
    fn say_update_awaits_window(&mut self, reason: Option<Cow<'static, str>>) {
        if self.update_ui.awaits_window == reason {
            return;
        }
        self.update_ui.awaits_window.clone_from(&reason);
        match reason {
            None => self.resolve_notice(NoticeKey::UpdateWaiting),
            Some(reason) => self.say_update_waits(&reason),
        }
    }

    /// Says once that an update waits for this window because of `reason`.
    /// The update asks again for a while, and was confirmed in what may be
    /// another window.
    pub(super) fn say_update_waits(&mut self, reason: &str) {
        let message = format!("An update is waiting for this window. {reason}");
        if !self.notices.says(NoticeKey::UpdateWaiting, &message) {
            self.report_notice(
                TransientNotice::warning(Raised::Asked, message).with_key(NoticeKey::UpdateWaiting),
            );
        }
    }

    /// Withdraws that an update waits for this window, which it lets go. One
    /// that couldn't be saved goes on saying why: the review leaves that to it.
    pub(super) fn end_update_wait(&mut self) {
        let unsaved = self
            .notices
            .recent()
            .find(|entry| {
                entry.notice.key == Some(NoticeKey::UpdateWaiting)
                    && entry.notice.severity == NoticeSeverity::Error
            })
            .and_then(|entry| entry.notice.details.clone());
        self.notices.resolve(NoticeKey::UpdateWaiting);
        if let Some(error) = unsaved {
            self.say_not_ready_for_update(&error);
        }
    }

    /// Says that an update found this window unable to save itself.
    pub(super) fn say_not_ready_for_update(&mut self, error: &str) {
        self.status = Some(
            TransientNotice::failure(
                Raised::Background,
                "This window wasn't ready for the update, so nothing was updated.",
                error,
            )
            .with_key(NoticeKey::UpdatePreparation),
        );
    }

    fn apply_update_action(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Check => {
                if !self.checks_by_itself() {
                    return Task::none();
                }
                self.start_update_check(CheckOrigin::Background)
            }
            Action::CheckNow => {
                if self.face_check_in_flight() {
                    Task::none()
                } else if self.can_retry_service_check() {
                    self.ask_service_to_check()
                } else {
                    self.start_update_check(CheckOrigin::Person)
                }
            }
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
                    self.status = Some(TransientNotice::success(
                        Raised::Asked,
                        "Copied the installer command",
                    ));
                    iced::clipboard::write(command)
                }
                _ => Task::none(),
            },
            Action::Stands(status) => self.update_stands(*status),
            Action::UpdateTo(version) => self.press_update(Button::Updating { version }),
            Action::GoBack(version) => self.press_update(Button::GoingBack { version }),
            Action::Answered { pressed, answer } => {
                self.update_answered(&pressed, answer);
                Task::none()
            }
            Action::ServiceCheckAsked(result) => {
                self.service_check_answered(result);
                Task::none()
            }
            Action::NightliesChosen => {
                // The save failed, which a notice says. Nothing reads the choice.
                if self.settings_persistence.base.early_updates != self.settings.early_updates {
                    return Task::none();
                }
                // What was found before may not be offered any more.
                if !self.update_ui.updating() {
                    self.update_ui.result.take_if(|found| {
                        matches!(
                            found,
                            UpdateState::Available { .. } | UpdateState::InstallerAvailable { .. }
                        )
                    });
                }
                if !self.service_updates() {
                    return self.start_update_check(CheckOrigin::About);
                }
                let asked = self.ask_service_to_check();
                if self.settings.check_for_updates {
                    return asked;
                }
                // The service says only what it gets ready. With automatic checks
                // off, About says what this window finds.
                Task::batch([asked, self.start_update_check(CheckOrigin::About)])
            }
            Action::OpenReleaseNotes(url) => match Url::parse(&url) {
                Ok(url) => self.open_external_url(url),
                Err(error) => {
                    self.status = Some(TransientNotice::failure(
                        Raised::Asked,
                        "Couldn't open the release notes: their address isn't valid.",
                        error,
                    ));
                    Task::none()
                }
            },
            Action::Checked(result) => {
                self.update_ui.checking = false;
                let origin = std::mem::take(&mut self.update_ui.check_origin);
                // Somebody chose otherwise since it started.
                if self.update_ui.checked_nightlies != self.settings.early_updates {
                    return self.start_update_check(origin);
                }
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
                        // `check_error` is only shown on the About page, so
                        // say so where the person is.
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't check for updates. Try again.",
                            &error,
                        ));
                        self.update_ui.check_error = Some(error);
                        self.update_ui.check_noticed = true;
                    }
                    // About shows its own failure; the background check's
                    // schedule and backoff stay its own. Keep passive About
                    // checks quiet on global `self.status` (explicit user
                    // clicks use `CheckOrigin::Person`).
                    Err(error) if origin == CheckOrigin::About => {
                        tracing::warn!(%error, "update check from About failed");
                        self.update_ui.check_error = Some(error);
                        self.update_ui.check_noticed = false;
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
                if self.service_updates()
                    && let Some(UpdateState::Available { release }) = &self.update_ui.result
                {
                    let version = release.version.clone();
                    return self.press_update(Button::Updating { version });
                }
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
                        chat_ui::copy_saying(
                            confirmation_details(confirmation, self.update_ui.job.as_ref()),
                            "Copied update details",
                        )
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
                self.status = Some(TransientNotice::success(
                    Raised::Asked,
                    "Copied update details",
                ));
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
            Action::CancelApply => {
                let Some(confirmation) = self.update_ui.confirmation.take() else {
                    return Task::none();
                };
                self.submit_update_cancellation(confirmation.nonce, |id, nonce| {
                    crate::update::decide(id, nonce, crate::update::UpdateChoice::Cancel)
                })
            }
            Action::InterruptWaiting(nonce) => {
                if !self.idle_wait().is_some_and(|wait| {
                    wait.confirmation.nonce == nonce
                        && interruptions_available(wait.confirmation).is_some()
                }) {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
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
                self.submit_update_cancellation(nonce, |id, _| {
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
                if let Err(failure) = result {
                    self.update_ui.submitted_confirmation = None;
                    // One that didn't cancel it leaves its outcome to be said.
                    self.update_ui.put_aside = None;
                    self.status = Some(failure.notice());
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
                    self.status = Some(TransientNotice::warning(Raised::Asked, reason));
                    return Task::none();
                }
                let Some(UpdateState::Available { release }) = &self.update_ui.result else {
                    return Task::none();
                };
                let cached = release.clone();
                if let Some(asking) = self.ask_before_update_loses_changes(Action::Apply) {
                    return asking;
                }
                self.update_ui.applying = true;
                if !crate::update::discovers_releases() {
                    return Self::spawn_apply_release(*cached);
                }
                let nightlies = self.settings.early_updates;
                cosmic::task::future(async move {
                    let refreshed =
                        refresh_feed_bounded(APPLY_FEED_REFRESH_TIMEOUT, move |cancel| {
                            crate::update::check(nightlies, &cancel)
                                .map_err(|error| error.to_string())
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
                    self.status = Some(TransientNotice::warning(Raised::Asked, reason));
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
                        self.status = Some(TransientNotice::success(
                            Raised::Asked,
                            format!("cagents {version} is already up to date"),
                        ));
                        Task::none()
                    }
                    ApplyFeedResolution::UseInstaller { release, command } => {
                        self.update_ui.applying = false;
                        let version = release.version.clone();
                        self.update_ui.result =
                            Some(UpdateState::InstallerAvailable { release, command });
                        self.status = Some(TransientNotice::warning(
                            Raised::Asked,
                            format!(
                                "cagents {version} is available via the installer command in About settings"
                            ),
                        ));
                        Task::none()
                    }
                }
            }
            Action::Applied(result) => {
                self.update_ui.applying = false;
                self.update_ui.restarting = false;
                match result {
                    Ok(job) => {
                        // What the last attempt said gives way to this one.
                        self.withdraw_update_failure();
                        self.update_ui.job = Some(*job);
                    }
                    Err(error) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't start the update.",
                            &error,
                        ));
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
                        let job = crate::update::status_for_ui()?;
                        let put_aside = job.as_ref().is_some_and(crate::update::is_put_aside);
                        Ok((job.map(Box::new), put_aside))
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(
                        |result: Result<_, crate::update::UpdateError>| {
                            result.map_err(|error| error.to_string())
                        },
                    );
                    Message::UpdateUi(match result {
                        Ok((Some(job), true)) => Action::PolledPutAside(expected_job, job),
                        result => Action::Polled(expected_job, result.map(|(job, _)| job)),
                    })
                })
            }
            Action::PolledPutAside(expected_job, job) => {
                // Put away in another window, or before this one opened.
                if self.update_ui.put_aside.as_ref() != Some(&job.id) {
                    self.resolve_notice(NoticeKey::UpdateVerification(job.id.clone()));
                    self.update_ui.put_aside = Some(job.id.clone());
                }
                self.apply_update_action(Action::Polled(expected_job, Ok(Some(job))))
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
                        if self
                            .update_ui
                            .failed()
                            .is_some_and(|failed| failed.id != job.id)
                        {
                            self.withdraw_update_failure();
                        }
                        if job.phase == UpdatePhase::Failed {
                            self.report_update_failure(&job);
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
                        let awaits_window =
                            confirmation.and_then(|_| self.renewed_review_awaits_window(&job));
                        self.update_ui.review_deferred = confirmation.is_some()
                            && (self.other_modal_is_open() || awaits_window.is_some());
                        self.update_ui.confirmation = confirmation
                            .filter(|_| !self.update_ui.review_deferred)
                            .cloned();
                        self.say_update_awaits_window(awaits_window);
                        let offer = self.offer_update_resume(&job);
                        self.update_ui.job = Some(job);
                        return Task::batch([offer, followup]);
                    }
                    Ok(None) => {
                        self.update_ui.review_deferred = false;
                        self.say_update_awaits_window(None);
                        self.update_ui.poll_retry = self.update_ui.updating();
                        if !self.update_ui.poll_retry {
                            self.withdraw_update_failure();
                            self.update_ui.job = None;
                        } else if let Some(job) = &mut self.update_ui.job {
                            job.confirmation = None;
                        }
                        self.update_ui.confirmation = None;
                    }
                    Err(error) => {
                        self.update_ui.review_deferred = false;
                        self.update_ui.poll_retry = true;
                        if let Some(job) = &mut self.update_ui.job {
                            job.confirmation = None;
                        }
                        self.update_ui.confirmation = None;
                        // Asked again until it answers; an update under way
                        // keeps its place in the header meanwhile.
                        tracing::warn!(%error, "update status poll failed");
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
                if let Some(asking) = self.ask_before_update_loses_changes(Action::Restart) {
                    return asking;
                }
                self.update_ui.restarting = true;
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
pub(in crate::app) mod tests;
