use super::*;
use crate::app::workspace_model_sync::CLOSE_TO_UPDATE;
use crate::update::UpdateJob;

/// Retained diagnostic context for an update notice so routine UI stays
/// concise while technical details and the update log remain one click away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UpdateNoticeRecord {
    pub version: String,
    pub headline: String,
    pub technical_details: String,
    pub log_path: Option<PathBuf>,
    pub details_expanded: bool,
}

impl UpdateNoticeRecord {
    /// Text placed on the clipboard when the user selects "Copy details".
    pub(super) fn clipboard_report(&self) -> String {
        let mut out = String::new();
        if !self.version.is_empty() {
            out.push_str(&format!("Update to cagents {}\n", self.version));
        }
        if !self.headline.is_empty() {
            out.push_str(&self.headline);
            out.push('\n');
        }
        if !self.technical_details.is_empty() && self.technical_details != self.headline {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&self.technical_details);
            out.push('\n');
        }
        if let Some(path) = &self.log_path {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("Log: {}\n", path.display()));
        }
        out.trim_end().to_owned()
    }

    pub(super) fn has_disclosure_details(&self) -> bool {
        (!self.technical_details.is_empty() && self.technical_details != self.headline)
            || self.log_path.is_some()
    }
}

/// Human-readable presentation of a failed or unverified update job.
pub(super) struct UpdateNoticePresentation {
    /// Compact one-line summary for tooltips, header status, and About.
    pub summary: String,
    /// Concise plain-English notice shown in the notices popover.
    pub notice: TransientNotice,
    /// Original `startup_gate::update_failure` notice message, kept so dedup
    /// against `startup_gate.reported_notice()` still matches rewritten notices.
    pub raw_startup_notice: Option<String>,
    /// Full diagnostic record kept for on-demand disclosure.
    pub record: UpdateNoticeRecord,
}

const MAX_INLINE_UPDATE_NOTICE_BYTES: usize = 220;
const MAX_INLINE_PROGRESS_BYTES: usize = 140;

/// Parts of what a build's updater wrote. The updater that wrote a job can be
/// an older or a newer build than this window, so these phrases stay as
/// released, whatever cagents calls the thing elsewhere.
const CENSUS_OR_RECOVERY_MARKERS: &[&str] = &[
    "update recovery is unverified",
    "original terminals were verified",
    "original terminals have verified continuity",
    "exact issued lineage",
    "differs from the pre-update census",
    "keep the checkpoint",
    "do not delete recovery state",
    "cannot recover this prepared checkpoint",
    "current daemon readiness and the original inventory are unverified",
    "partial checkpoint restoration is unverified",
    "a different source owns the checkpoint",
    "no pre-update terminal census exists",
    "no pre-update census exists",
    "fresh readiness verification is pending",
    "the ready daemon's identity or inventory differs",
    "the daemon answered but is not ready; retained or pending restoration",
    "the listed inventory matches but the daemon is not ready",
    "recovery lineage could not be verified",
];

pub(super) fn is_internal_census_dump(message: &str) -> bool {
    let lower = message.to_lowercase();
    CENSUS_OR_RECOVERY_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn normalized_log_path(path: &Path) -> Option<PathBuf> {
    (!path.as_os_str().is_empty()).then(|| path.to_path_buf())
}

fn version_subject(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        "Update".to_owned()
    } else {
        format!("Update to {trimmed}")
    }
}

/// Extracts a positive missing count from census diagnostics such as
/// `"missing 3, unexpected 0"` or `"(2 missing, 1 unexpected)"`.
fn extract_missing_count(lower: &str) -> Option<usize> {
    for rest in lower.split("missing ").skip(1) {
        let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if let Ok(count) = digits.parse::<usize>()
            && count > 0
        {
            return Some(count);
        }
    }
    let before_missing: Vec<&str> = lower.split(" missing").collect();
    for segment in before_missing
        .iter()
        .take(before_missing.len().saturating_sub(1))
    {
        let digits: String = segment
            .chars()
            .rev()
            .take_while(|ch| ch.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if let Ok(count) = digits.parse::<usize>()
            && count > 0
        {
            return Some(count);
        }
    }
    None
}

/// Extracts a positive `"N saved pane(s) could not reconnect"` count if present.
fn extract_unreconnected_panes(lower: &str) -> Option<usize> {
    for needle in [
        " saved panes could not reconnect",
        " saved pane could not reconnect",
        " saved panes couldn't reconnect",
        " saved pane couldn't reconnect",
    ] {
        if let Some((prefix, _)) = lower.split_once(needle) {
            let digits: String = prefix
                .trim_end()
                .chars()
                .rev()
                .take_while(|ch| ch.is_ascii_digit())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if let Ok(count) = digits.parse::<usize>()
                && count > 0
            {
                return Some(count);
            }
        }
    }
    None
}

fn truncate_cleanly(text: &str, max_bytes: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= max_bytes {
        return collapsed;
    }
    let mut end = (0..=max_bytes)
        .rev()
        .find(|&idx| collapsed.is_char_boundary(idx))
        .unwrap_or(0);
    if let Some(space) = collapsed[..end].rfind(' ')
        && space >= max_bytes / 2
    {
        end = space;
    }
    let trimmed = collapsed[..end]
        .trim_end_matches(|ch: char| ch.is_ascii_punctuation() || ch.is_whitespace());
    format!("{trimmed}…")
}

fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_lowercase().chain(chars).collect()
    })
}

fn first_sentence_or_clamped(text: &str, max_bytes: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((first, _)) = collapsed.split_once(". ")
        && !first.is_empty()
        && first.len() < max_bytes
    {
        return format!("{first}.");
    }
    truncate_cleanly(&collapsed, max_bytes)
}

fn has_internal_jargon(lower: &str) -> bool {
    lower.contains("--no-start")
        || lower.contains("exact issued lineage")
        || lower.contains("pre-update census")
        || lower.contains("prepared checkpoint")
        || lower.contains("do not delete recovery state")
}

/// Words of the machinery, which say nothing to someone who only updated.
fn is_for_developers(lower: &str) -> bool {
    has_internal_jargon(lower)
        || [
            "daemon",
            "protocol",
            "socket",
            "os error",
            "checkpoint",
            "exit status",
            "launch fence",
            "ownership",
            "inventory",
            "descriptor",
            "live window",
        ]
        .iter()
        .any(|word| lower.contains(word))
        || lower
            .split_whitespace()
            .any(|word| word.trim_start_matches(['`', '"', '(']).starts_with('/'))
}

/// `text`, a worker's own account of a failure, led by what it is about where
/// it doesn't say so itself.
fn led_by_the_update(text: &str) -> String {
    let lower = text.to_lowercase();
    if ["update", "the update", "cagents "]
        .iter()
        .any(|lead| lower.starts_with(lead))
    {
        text.to_owned()
    } else {
        format!("Update failed: {text}")
    }
}

/// Formats a failed or unverified update job for display, keeping internal
/// census/lineage walls out of the headline and tucked behind on-demand
/// disclosure.
pub(super) fn present_update_failure(job: &UpdateJob) -> UpdateNoticePresentation {
    let raw = job.message.trim().to_owned();
    let lower = raw.to_lowercase();
    let log_path = normalized_log_path(&job.log_path);
    let subject = version_subject(&job.version);

    // It names the person's own changes, so all of it is said, whatever words
    // their names hold.
    if raw.contains(CLOSE_TO_UPDATE) {
        let headline = led_by_the_update(&raw);
        let reported = startup_gate::update_failure(&job.message).notice.message;
        return UpdateNoticePresentation {
            summary: headline.split_whitespace().collect::<Vec<_>>().join(" "),
            notice: TransientNotice::error(Raised::Asked, headline.clone()),
            raw_startup_notice: (headline != reported).then_some(reported),
            record: UpdateNoticeRecord {
                version: job.version.clone(),
                headline,
                technical_details: raw,
                log_path,
                details_expanded: false,
            },
        };
    }

    if is_internal_census_dump(&raw) {
        let missing = extract_missing_count(&lower);
        let (summary, headline) = if let Some(consoles) =
            crate::chat::unfinished::quoted_disconnected_consoles(&raw)
        {
            let summary = format!(
                "{subject} needs attention — {}",
                lowercase_first(consoles.trim_end_matches('.'))
            );
            // The agents named can be only some of what wasn't found.
            let all = missing
                .filter(|&missing| missing > 1)
                .map(|missing| {
                    format!(" In all, {missing} saved chats and terminals couldn't be verified.")
                })
                .unwrap_or_default();
            let headline = format!("{summary}. Press Try again in the pane to reconnect.{all}");
            (summary, headline)
        } else if let Some(missing) = missing {
            let noun = if missing == 1 {
                "saved chat or terminal"
            } else {
                "saved chats and terminals"
            };
            let summary =
                format!("{subject} needs attention — {missing} {noun} couldn't be verified");
            let headline =
                format!("{summary}. Your running chats and terminals were left untouched.");
            (summary, headline)
        } else if lower.contains("differs from the pre-update census")
            || lower.contains("original terminals were verified")
            || lower.contains("exact issued lineage")
        {
            let summary = format!(
                "{subject} needs attention — saved chats and terminals couldn't be verified"
            );
            let headline =
                format!("{summary}. Your running chats and terminals were left untouched.");
            (summary, headline)
        } else if lower.contains("prepared checkpoint") || lower.contains("keep the checkpoint") {
            let summary = format!("{subject} needs a recovery check");
            let headline = format!(
                "{subject} couldn't finish verifying recovery. Your saved panes were kept."
            );
            (summary, headline)
        } else {
            let summary = format!("{subject} couldn't be verified");
            let headline = format!(
                "{subject} couldn't finish verifying the background service. Open details or the log to inspect."
            );
            (summary, headline)
        };
        let notice = TransientNotice::warning(Raised::Asked, headline.clone());
        let record = UpdateNoticeRecord {
            version: job.version.clone(),
            headline,
            technical_details: raw,
            log_path,
            details_expanded: false,
        };
        return UpdateNoticePresentation {
            summary,
            notice,
            raw_startup_notice: None,
            record,
        };
    }

    if startup_gate::is_retained_report(&lower) {
        let base = startup_gate::update_failure(&job.message);
        let headline = format!(
            "{subject} couldn't reconnect every saved chat and terminal. Original processes are still running."
        );
        let notice = TransientNotice::warning(Raised::Asked, headline.clone());
        let record = UpdateNoticeRecord {
            version: job.version.clone(),
            headline,
            technical_details: base.notice.details.unwrap_or(raw),
            log_path,
            details_expanded: false,
        };
        return UpdateNoticePresentation {
            summary: base.summary,
            notice,
            raw_startup_notice: Some(base.notice.message),
            record,
        };
    }

    let base = startup_gate::update_failure(&job.message);
    let preserve_verbatim = super::super::command_text::trailing_command(&base.notice.message)
        .is_some()
        || lower.contains("was put back and your windows reopened");

    if !preserve_verbatim
        && (base.notice.message.len() > MAX_INLINE_UPDATE_NOTICE_BYTES
            || is_for_developers(&base.notice.message.to_lowercase()))
    {
        let concise = if is_for_developers(&base.notice.message.to_lowercase()) {
            match job.version.trim() {
                "" => "Update failed: something went wrong.".to_owned(),
                version => {
                    format!("Update failed: something went wrong while updating to {version}.")
                }
            }
        } else {
            led_by_the_update(&first_sentence_or_clamped(
                &base.notice.message,
                MAX_INLINE_UPDATE_NOTICE_BYTES,
            ))
        };
        let summary = concise.trim_end_matches('.').to_owned();
        let notice = TransientNotice::error(Raised::Asked, concise.clone());
        let record = UpdateNoticeRecord {
            version: job.version.clone(),
            headline: concise,
            technical_details: raw,
            log_path,
            details_expanded: false,
        };
        return UpdateNoticePresentation {
            summary,
            notice,
            raw_startup_notice: Some(base.notice.message),
            record,
        };
    }

    let headline = if preserve_verbatim {
        base.notice.message.clone()
    } else {
        led_by_the_update(&base.notice.message)
    };
    let summary = if preserve_verbatim {
        base.summary
    } else {
        headline.trim_end_matches('.').to_owned()
    };
    let raw_startup_notice = (headline != base.notice.message).then(|| base.notice.message.clone());
    let notice = TransientNotice {
        message: headline.clone(),
        ..base.notice
    };
    let record = UpdateNoticeRecord {
        version: job.version.clone(),
        headline,
        technical_details: raw,
        log_path,
        details_expanded: false,
    };
    UpdateNoticePresentation {
        summary,
        notice,
        raw_startup_notice,
        record,
    }
}

/// Formats a completed update notice, keeping short ordinary messages intact
/// and collapsing any verbose or jargon-heavy report behind disclosure.
pub(super) fn present_update_complete(
    job: &UpdateJob,
) -> (TransientNotice, Option<UpdateNoticeRecord>) {
    let raw = job.message.trim().to_owned();
    let lower = raw.to_lowercase();
    let log_path = normalized_log_path(&job.log_path);
    let verbose_or_jargon =
        is_internal_census_dump(&raw) || has_internal_jargon(&lower) || raw.len() > 260;

    if verbose_or_jargon {
        let headline = if let Some(count) = extract_unreconnected_panes(&lower) {
            let noun = if count == 1 {
                "saved pane"
            } else {
                "saved panes"
            };
            format!(
                "Updated to {} — {count} {noun} couldn't reconnect",
                job.version
            )
        } else {
            format!("Updated to cagents {}", job.version)
        };
        let notice = TransientNotice::success(Raised::Asked, headline.clone())
            .with_key(NoticeKey::UpdateVerification(job.id.clone()));
        let record = UpdateNoticeRecord {
            version: job.version.clone(),
            headline,
            technical_details: raw,
            log_path,
            details_expanded: false,
        };
        return (notice, Some(record));
    }

    let headline = format!("Updated to cagents {}", job.version);
    // The message opens with the headline; details hold only what it adds.
    let added = raw.strip_prefix(&headline).unwrap_or(&raw).trim_start();
    let added = (!added.is_empty()).then(|| added.to_owned());
    let mut notice = TransientNotice::success(Raised::Asked, headline);
    if let Some(added) = added {
        notice = notice.with_details(added);
    }
    (notice, None)
}

/// Shortens an in-progress update job message for the header control tooltip.
pub(super) fn compact_progress_message(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return "Working…".to_owned();
    }
    if is_internal_census_dump(trimmed) || has_internal_jargon(&trimmed.to_lowercase()) {
        return "Verifying update recovery…".to_owned();
    }
    truncate_cleanly(trimmed, MAX_INLINE_PROGRESS_BYTES)
}

pub(in crate::app) fn notice_way_on_id(entry_id: u64) -> String {
    format!("chrome.notices.update.way-on.{entry_id}")
}

pub(in crate::app) fn notice_toggle_details_id(entry_id: u64) -> String {
    format!("chrome.notices.update.toggle.{entry_id}")
}

pub(in crate::app) fn notice_copy_details_id(entry_id: u64) -> String {
    format!("chrome.notices.update.copy.{entry_id}")
}

pub(in crate::app) fn notice_open_log_id(entry_id: u64) -> String {
    format!("chrome.notices.update.log.{entry_id}")
}

impl Cagents {
    /// Says how the failed or refused `job` ended, once: in the status bar
    /// and in Notices, as any answer, until someone puts it away.
    pub(super) fn report_update_failure(&mut self, job: &UpdateJob) {
        let (notice, raw_startup_notice) = match &job.refusal {
            Some(refusal) => (
                TransientNotice::warning(
                    Raised::Asked,
                    format!("Update not installed: {}.", refusal.past_summary()),
                )
                .with_details(refusal.details().join("\n")),
                None,
            ),
            None => {
                let failure = present_update_failure(job);
                self.remember_update_notice_record(&job.id, failure.record);
                (failure.notice, failure.raw_startup_notice)
            }
        };
        let told = Some((job.id.clone(), notice.message.clone()));
        // This window may have said the same as it restored its panes.
        let reported = self.startup_gate.reported_notice();
        let already_reported = reported.is_some_and(|reported| {
            reported == notice.message || raw_startup_notice.as_deref() == Some(reported)
        });
        if self.update_ui.put_aside.as_ref() == Some(&job.id)
            || self.update_ui.told_failure == told
            || already_reported
        {
            return;
        }
        self.update_ui.told_failure = told;
        self.status = Some(notice.with_key(NoticeKey::UpdateVerification(job.id.clone())));
    }

    /// Withdraws what the last update's failure said, which another attempt
    /// or a later install has settled.
    pub(super) fn withdraw_update_failure(&mut self) {
        if let Some(job) = self.update_ui.failed() {
            let key = NoticeKey::UpdateVerification(job.id.clone());
            self.resolve_notice(key);
        }
    }

    /// Someone is putting away the notice `id`, or every one. If the last
    /// update's failure is among them, no window brings it up again.
    pub(in crate::app) fn put_update_failure_aside(&mut self, id: Option<u64>) -> Task<Message> {
        let Some(job) = self.update_ui.failed().map(|job| job.id.clone()) else {
            return Task::none();
        };
        let key = NoticeKey::UpdateVerification(job.clone());
        if self.update_ui.put_aside.as_ref() == Some(&job)
            || !self.notices.recent().any(|entry| {
                id.is_none_or(|id| entry.id == id) && entry.notice.key.as_ref() == Some(&key)
            })
        {
            return Task::none();
        }
        self.update_ui.put_aside = Some(job.clone());
        cosmic::Task::future(async move {
            let kept =
                tokio::task::spawn_blocking(move || crate::update::put_failure_aside(&job)).await;
            match kept {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "could not record that the update's failure was put away");
                }
                Err(error) => {
                    tracing::warn!(%error, "could not record that the update's failure was put away");
                }
            }
        })
        .discard()
    }

    /// The one thing to do about the failed update `entry` reports, while
    /// something can be done from here. One that ends with a command to run
    /// offers that instead.
    pub(in crate::app) fn update_way_on(&self, entry: &LoggedNotice) -> Option<NoticeAction> {
        let state = &self.update_ui;
        let failed = state.failed()?;
        if entry.notice.key.as_ref() != Some(&NoticeKey::UpdateVerification(failed.id.clone()))
            || state.applying
            || state.restarting
            || self.window_update_blocker().is_some()
            || super::super::command_text::trailing_command(&entry.notice.message).is_some()
        {
            return None;
        }
        let (label, name, action) = if state.superseded.is_some() {
            (
                "Reopen windows",
                "Reopen windows with the installed build".to_owned(),
                Action::Restart,
            )
        } else if let Some(UpdateState::Available { release }) = &state.result {
            (
                CommonAction::TryAgain.label(),
                format!("Try again to update to {}", release.version),
                Action::Apply,
            )
        } else if state.checking {
            return None;
        } else {
            // No release is known to try again with, so a check finds one.
            (
                "Check for updates",
                "Check for an update to try again with".to_owned(),
                Action::CheckNow,
            )
        };
        Some(NoticeAction::new(
            label,
            name,
            notice_way_on_id(entry.id),
            Message::UpdateUi(action),
        ))
    }

    /// Keyboard focus targets rendered for an update notice's on-demand
    /// disclosure controls, in visual order.
    pub(in crate::app) fn update_notice_focus_ids(
        &self,
        entry_id: u64,
        job_id: &str,
    ) -> Vec<std::borrow::Cow<'static, str>> {
        let Some(record) = self.update_ui.notice_records.get(job_id) else {
            return Vec::new();
        };
        if !record.has_disclosure_details() {
            return Vec::new();
        }
        let mut ids = vec![
            std::borrow::Cow::Owned(notice_toggle_details_id(entry_id)),
            std::borrow::Cow::Owned(notice_copy_details_id(entry_id)),
        ];
        if record.log_path.is_some() {
            ids.push(std::borrow::Cow::Owned(notice_open_log_id(entry_id)));
        }
        ids
    }

    /// On-demand technical disclosure controls and expandable diagnostics for
    /// an update notice inside Notices.
    pub(in crate::app) fn update_notice_disclosure_views(
        &self,
        entry_id: u64,
        job_id: &str,
    ) -> Vec<Element<'_, Message>> {
        let Some(record) = self.update_ui.notice_records.get(job_id) else {
            return Vec::new();
        };
        if !record.has_disclosure_details() {
            return Vec::new();
        }
        let toggle_label = if record.details_expanded {
            "Hide details"
        } else {
            "Show details"
        };
        let mut buttons = vec![
            super::super::notice_surface_quiet_action(
                toggle_label,
                if record.details_expanded {
                    "Hide technical update details"
                } else {
                    "Show technical update details"
                },
                widget::Id::new(notice_toggle_details_id(entry_id)),
                Message::UpdateUi(Action::ToggleNoticeDetails(job_id.to_owned())),
            ),
            super::super::notice_surface_quiet_action(
                "Copy details",
                "Copy technical update details to the clipboard",
                widget::Id::new(notice_copy_details_id(entry_id)),
                Message::UpdateUi(Action::CopyNoticeDetails(job_id.to_owned())),
            ),
        ];
        if record.log_path.is_some() {
            buttons.push(super::super::notice_surface_quiet_action(
                "Open log",
                "Open the update log file",
                widget::Id::new(notice_open_log_id(entry_id)),
                Message::UpdateUi(Action::OpenNoticeLog(job_id.to_owned())),
            ));
        }
        let mut views = vec![widget::flex_row(buttons).spacing(space::XS as u16).into()];
        if record.details_expanded {
            let mut body = record.technical_details.clone();
            if let Some(path) = &record.log_path {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str(&format!("Log: {}", path.display()));
            }
            views.push(super::super::notice_detail(body));
        }
        views
    }
}
