//! The one button, and the few words, of an update that the background service
//! carries out by itself; see [`crate::update::face`].
//!
//! The window shows what this computer's service says and decides nothing. It
//! looks for a version only when the person asks for that, having told cagents
//! not to look by itself.

use super::*;
use crate::{
    control::ControlClient,
    terminal_ipc::named::StartUpdateRequest,
    update::{
        direct::Answer,
        face::{Question, Status, precedes},
    },
};

const CARRY_ON: &str = "chats and terminals carry on";

fn chip_label(button: &Button) -> &'static str {
    match button {
        Button::Update { .. } => "Update",
        Button::Updating { .. } => "Updating…",
        Button::GoingBack { .. } => "Going back…",
    }
}

fn chip_tip(button: &Button) -> String {
    format!("{} — {CARRY_ON}", button.label())
}

#[derive(Default)]
pub(super) struct Face {
    status: Option<Status>,
    /// What the person pressed for, until the service says so.
    pressed: Option<Button>,
    /// The button's label and its shaped width, measured as it changes rather
    /// than on every layout of the tab strip.
    chip: Option<(&'static str, f32)>,
    /// The version this window announced as updated, while waiting for linked
    /// computers to follow.
    said_updated: Option<String>,
    /// Last rendered `(news, exceptions)` for the active updated notice, so
    /// identical status updates do not re-record it.
    last_updated_notice: Option<(String, Vec<String>)>,
    /// Whether a manual "Check again" request to the local background service
    /// is currently in flight, preventing duplicate concurrent IPC calls.
    asking_check: bool,
    news: Option<async_channel::Receiver<Status>>,
}

impl Face {
    /// What to press, or what that led to.
    pub(super) fn button(&self) -> Option<Button> {
        self.pressed
            .clone()
            .or_else(|| self.status.as_ref()?.button())
    }

    pub(super) fn is_shown(&self) -> bool {
        self.chip.is_some()
    }

    pub(super) fn width(&self) -> Option<f32> {
        let (_, text) = self.chip.as_ref()?;
        Some(design::ROW_ICON_SIZE as f32 + space::XS + 2.0 * space::S + text + 4.0)
    }

    /// Measures the button's label again, in a font that has changed.
    pub(super) fn measure_again(&mut self) {
        self.chip = None;
        self.measure();
    }

    fn measure(&mut self) {
        let label = self.button().map(|button| chip_label(&button));
        if label != self.chip.map(|(label, _)| label) {
            self.chip = label.map(|label| {
                let width = chrome_ui::measure_tab_title(label);
                (label, width)
            });
        }
    }
}

/// Whether a service that belongs to this window's version gets new versions
/// itself. A build from source and a system package have none to get, and on a
/// Mac the person runs the installer.
pub(super) fn service_gets_versions() -> bool {
    cfg!(target_os = "linux") && crate::install::Install::of_running().is_ok()
}

/// Asks this computer's service for as long as the window is open, whichever
/// computer the window works with.
fn follow(news: &async_channel::Sender<Status>) {
    let mut known: Option<String> = None;
    while !news.is_closed() {
        let followed: Result<(), String> =
            notification_ui::connect_here().and_then(|mut service| {
                loop {
                    let asked = Instant::now();
                    let question = Question {
                        known: known.clone(),
                        told: None,
                        hold_seconds: Question::HOLD.as_secs(),
                    };
                    let Some(status) = service
                        .update_status(question)
                        .map_err(|error| error.to_string())?
                    else {
                        return Ok(());
                    };
                    if known.as_ref() != Some(&status.revision) {
                        known = Some(status.revision.clone());
                        if news.send_blocking(status).is_err() {
                            return Ok(());
                        }
                    }
                    // A later service may see this otherwise, and must not be
                    // asked without a pause.
                    if asked.elapsed() < Duration::from_millis(100) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            });
        // Either the window is gone, or the service is older than this
        // question and brings a window of its own version.
        let Err(error) = followed else {
            return;
        };
        tracing::debug!(%error, "lost sight of updates");
        crate::daemon_health::wait_to_retry(|| news.is_closed());
    }
}

/// Sends a press to the service on this computer, checking the next service's
/// status if the old one disconnected while giving way to a concurrent press.
async fn ask_press(request: StartUpdateRequest) -> Result<Option<Answer>, String> {
    tokio::task::spawn_blocking(move || {
        let mut service = notification_ui::connect_here()?;
        match service.start_update(request.clone()) {
            Ok(answer) => Ok(answer),
            Err(error) if error.is_daemon_changing() => {
                let version = request.version.as_deref();
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Ok(mut next) = notification_ui::connect_here()
                        && let Ok(Some(status)) = next.update_status(Question::default())
                    {
                        if press_reached(&status, version, request.back) {
                            return Ok(Some(Answer::Newest));
                        }
                        if let Some(updating) = status.here.updating {
                            return Ok(Some(Answer::Switching(updating)));
                        }
                    }
                    if Instant::now() >= deadline {
                        return Err(error.to_string());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(error) => Err(error.to_string()),
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

fn press_reached(status: &Status, version: Option<&str>, back: bool) -> bool {
    let Some(version) = version else {
        return false;
    };
    status.here.running == version || (!back && precedes(version, &status.here.running))
}

fn press_underway_or_reached(status: &Status, pressed: &Button) -> bool {
    let back = matches!(pressed, Button::GoingBack { .. });
    status.here.updating.is_some() || press_reached(status, Some(pressed.version()), back)
}

/// Sends the service on this computer one request.
async fn ask<T: Send + 'static>(
    request: impl FnOnce(&mut ControlClient) -> Result<T, crate::control::ControlError> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || {
        let mut service = notification_ui::connect_here()?;
        request(&mut service).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Tells the service that the person has seen the news about `version`, so
/// that no other window brings it.
fn seen(version: String) -> Task<Message> {
    cosmic::Task::future(async move {
        let question = Question {
            told: Some(version),
            ..Question::default()
        };
        if let Err(error) = ask(move |service| service.update_status(question)).await {
            tracing::info!(%error, "could not say that the news of an update was seen");
        }
    })
    .discard()
}

struct News(async_channel::Receiver<Status>);

impl PartialEq for News {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for News {}

impl std::hash::Hash for News {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
    }
}

impl Cagents {
    pub(in crate::app) fn follow_updates(&mut self) {
        let (sender, receiver) = async_channel::bounded(4);
        self.update_ui.face.news = Some(receiver);
        let _ = std::thread::Builder::new()
            .name("cagents-updates".into())
            .spawn(move || follow(&sender));
    }

    pub(super) fn update_news(&self) -> Subscription<Message> {
        let Some(news) = &self.update_ui.face.news else {
            return Subscription::none();
        };
        Subscription::run_with(News(news.clone()), |news| {
            iced::futures::stream::unfold(news.0.clone(), |news| async move {
                news.recv().await.ok().map(|status| (status, news))
            })
        })
        .map(|status| Message::UpdateUi(Action::Stands(Box::new(status))))
    }

    /// The service says where updates stand.
    pub(super) fn update_stands(&mut self, status: Status) -> Task<Message> {
        let mut task = Task::none();
        let running = &status.here.running;
        let went_back_by_choice = status
            .here
            .updated
            .as_ref()
            .is_some_and(|from| precedes(running, from));
        let notice_update = if status.here.updated.is_some() {
            let news = status.updated();
            let exceptions = status.exceptions();
            let waiting = !went_back_by_choice
                && status.computer_counts().is_some()
                && status.all_run().is_none();
            self.update_ui.face.said_updated = waiting.then(|| running.clone());
            self.update_ui.face.last_updated_notice =
                waiting.then(|| (news.clone(), exceptions.clone()));
            task = seen(running.clone());
            Some((news, exceptions))
        } else if let Some(announced) = self.update_ui.face.said_updated.as_deref() {
            if announced != running || status.computer_counts().is_none() {
                self.update_ui.face.said_updated = None;
                self.update_ui.face.last_updated_notice = None;
                None
            } else {
                let next = (status.updated(), status.exceptions());
                let all_done = status.all_run().is_some();
                if all_done {
                    self.update_ui.face.said_updated = None;
                }
                if self.update_ui.face.last_updated_notice.as_ref() != Some(&next) {
                    self.update_ui.face.last_updated_notice = (!all_done).then(|| next.clone());
                    Some(next)
                } else {
                    if all_done {
                        self.update_ui.face.last_updated_notice = None;
                    }
                    None
                }
            }
        } else {
            None
        };
        if let Some((news, exceptions)) = notice_update {
            let key = if went_back_by_choice {
                NoticeKey::WentBackByChoice(running.clone())
            } else {
                NoticeKey::Updated(running.clone())
            };
            let mut notice = TransientNotice::success(Raised::Asked, news).with_key(key);
            if !exceptions.is_empty() {
                notice = notice.with_details(exceptions.join("\n"));
            }
            self.notices.record(notice);
        }
        let before = self
            .update_ui
            .face
            .status
            .as_ref()
            .and_then(|status| status.here.went_back.clone());
        if before != status.here.went_back {
            if let Some(before) = before {
                self.resolve_notice(NoticeKey::WentBack(before.version));
            }
            if let (Some(words), Some(now)) = (status.went_back(), &status.here.went_back) {
                self.notices.record(
                    TransientNotice::new(Raised::Asked, NoticeSeverity::Warning, words)
                        .with_key(NoticeKey::WentBack(now.version.clone())),
                );
            }
        }
        let face = &mut self.update_ui.face;
        if let Some(pressed) = &face.pressed
            && (status.here.updating.is_some()
                || status.here.running == pressed.version()
                || status
                    .here
                    .went_back
                    .as_ref()
                    .is_some_and(|it| it.version == pressed.version()))
        {
            face.pressed = None;
        }
        face.status = Some(status);
        face.measure();
        task
    }

    /// Someone pressed "Update to" or "Back to" a version, and `pressed` is
    /// what the button becomes.
    pub(super) fn press_update(&mut self, pressed: Button) -> Task<Message> {
        let face = &mut self.update_ui.face;
        if face.pressed.is_some() {
            return Task::none();
        }
        face.pressed = Some(pressed.clone());
        face.measure();
        self.resolve_notice(NoticeKey::UpdateRefused);
        cosmic::task::future(async move {
            let request = StartUpdateRequest {
                version: Some(pressed.version().to_owned()),
                back: matches!(pressed, Button::GoingBack { .. }),
            };
            let answer = ask_press(request).await;
            Message::UpdateUi(Action::Answered { pressed, answer })
        })
    }

    pub(super) fn update_answered(
        &mut self,
        pressed: &Button,
        answer: Result<Option<Answer>, String>,
    ) {
        // Once an update has begun the status says so, before the answer does.
        let face = &mut self.update_ui.face;
        face.pressed = None;
        face.measure();
        let reason = match answer {
            Ok(Some(Answer::Started(_) | Answer::Switching(_) | Answer::Newest)) => None,
            Ok(Some(Answer::Failed(reason))) => Some(reason),
            Err(_)
                if face
                    .status
                    .as_ref()
                    .is_some_and(|status| press_underway_or_reached(status, pressed)) =>
            {
                None
            }
            Err(reason) => Some(reason),
            Ok(None) => Some("The background service is an older version.".to_owned()),
        };
        if let Some(reason) = reason {
            let version = pressed.version();
            let refused = match pressed {
                Button::GoingBack { .. } => format!("Couldn't go back to {version}"),
                Button::Update { .. } | Button::Updating { .. } => {
                    format!("Couldn't update to {version}")
                }
            };
            self.notices.record(
                TransientNotice::failure(Raised::Asked, refused, reason)
                    .with_key(NoticeKey::UpdateRefused),
            );
        }
    }

    /// Someone puts away the notice `id`, or every one. A version that didn't
    /// work here is then no news in any window, and a dismissed updated notice
    /// stops re-opening for intermediate linked-computer updates.
    pub(in crate::app) fn put_update_news_aside(&mut self, id: Option<u64>) -> Task<Message> {
        let mut clear_updated = false;
        let seen_went_back: Vec<_> = self
            .notices
            .recent()
            .filter(|entry| id.is_none_or(|id| entry.id == id))
            .filter_map(|entry| match &entry.notice.key {
                Some(NoticeKey::WentBack(version)) => Some(seen(version.clone())),
                Some(NoticeKey::Updated(version))
                    if self.update_ui.face.said_updated.as_deref() == Some(version.as_str()) =>
                {
                    clear_updated = true;
                    None
                }
                _ => None,
            })
            .collect();
        if clear_updated {
            self.update_ui.face.said_updated = None;
            self.update_ui.face.last_updated_notice = None;
        }
        Task::batch(seen_went_back)
    }

    pub(super) fn face_control(&self) -> Option<Element<'_, Message>> {
        let button = self.update_ui.face.button()?;
        let (selected, press) = match &button {
            Button::Update { version } => (
                true,
                (!self.modal_is_open())
                    .then(|| Message::UpdateUi(Action::UpdateTo(version.clone()))),
            ),
            Button::Updating { .. } | Button::GoingBack { .. } => (false, None),
        };
        let label = chip_label(&button);
        let hint = chip_tip(&button);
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
        let control = widget::button::custom(
            widget::container(content)
                .class(design::transparent())
                .center_y(Length::Fill),
        )
        .name(label)
        .selected(selected)
        .class(crate::ui_controls::control_style(selected, None))
        .height(design::PRIMARY_CONTROL_SIZE)
        .padding([0.0, space::S])
        .id(widget::Id::new(WAITING_CONTROL_ID))
        .on_press_maybe(press);
        Some(if selected {
            crate::interaction::tooltip(control, hint)
        } else {
            crate::interaction::disabled_tooltip(control, hint)
        })
    }

    /// Whether the service gets new versions and starts them, so that this
    /// window has none to offer. One older than that doesn't say where updates
    /// stand.
    pub(super) fn service_updates(&self) -> bool {
        self.update_ui.service_gets_versions && self.update_ui.face.status.is_some()
    }

    /// Whether this window looks for releases without being asked.
    pub(super) fn checks_by_itself(&self) -> bool {
        self.settings.check_for_updates && !self.service_updates()
    }

    /// Whether a background-service check or switch is already in flight, so
    /// manual check actions should be ignored.
    pub(super) fn face_check_in_flight(&self) -> bool {
        self.update_ui.face.asking_check
            || matches!(
                self.update_ui.face.button(),
                Some(Button::Updating { .. } | Button::GoingBack { .. })
            )
            || self
                .update_ui
                .face
                .status
                .as_ref()
                .is_some_and(|status| status.here.checking)
    }

    /// Whether About offers "Check again" to wake the local background service.
    pub(super) fn can_retry_service_check(&self) -> bool {
        let Some(status) = self.update_ui.face.status.as_ref() else {
            return false;
        };
        self.update_ui.face.button().is_none()
            && status.here.preparing.is_none()
            && !status.here.checking
            && !self.update_ui.face.asking_check
            && (status.here.trouble.is_some() || status.here.offline)
    }

    /// Asks the local background service to check for updates now.
    pub(super) fn ask_service_to_check(&mut self) -> Task<Message> {
        if self.update_ui.face.asking_check {
            return Task::none();
        }
        self.update_ui.face.asking_check = true;
        cosmic::task::future(async {
            let result = tokio::task::spawn_blocking(|| {
                let socket = crate::terminal_ipc::local_daemon_socket_path()
                    .map_err(|error| error.to_string())?;
                let answer = crate::terminal_ipc::any_version::ask(
                    &socket,
                    &crate::terminal_ipc::any_version::Ask::new(
                        crate::terminal_ipc::any_version::PREPARE,
                    ),
                    Instant::now() + Duration::from_secs(5),
                )
                .map_err(|error| error.to_string())?;
                match answer {
                    crate::terminal_ipc::any_version::Answer {
                        prepare: Some(accepted),
                        ..
                    } if accepted.accepted => Ok(()),
                    crate::terminal_ipc::any_version::Answer {
                        refused: Some(refused),
                        ..
                    } => Err(refused.why),
                    _ => Err("The background service is an older version.".to_owned()),
                }
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::UpdateUi(Action::ServiceCheckAsked(result))
        })
    }

    pub(super) fn service_check_answered(&mut self, result: Result<(), String>) {
        self.update_ui.face.asking_check = false;
        if let Err(error) = result {
            self.status = Some(TransientNotice::failure(
                Raised::Asked,
                "Couldn't check for updates. Try again.",
                error,
            ));
        }
    }

    /// Where updates stand, for About, once the service has something to say.
    /// `looked` and `check` are what this window found when it was asked to
    /// look, and the button that asks it.
    pub(super) fn face_summary(
        &self,
        looked: &str,
        looked_failed: bool,
        check: Option<&'static str>,
        can_check_by_hand: bool,
    ) -> Option<UpdateFace> {
        let status = self.update_ui.face.status.as_ref()?;
        let button = self.update_ui.face.button();
        let serves = self.service_updates();
        if !(serves || status.speaks() || button.is_some()) {
            return None;
        }
        let asking =
            self.update_ui.face.asking_check && button.is_none() && status.here.preparing.is_none();
        // The service doesn't look by itself then, so the person does it here.
        let by_hand = serves
            && !self.settings.check_for_updates
            && button.is_none()
            && status.here.preparing.is_none()
            && !status.here.checking
            && !status.here.offline
            && !asking
            && status.here.trouble.is_none();
        let found = match &self.update_ui.result {
            Some(UpdateState::Available { release }) if by_hand => Some(release),
            _ => None,
        };
        // A window can stay open while the service goes on to what it found.
        let runs = found.is_some_and(|it| !precedes(&status.here.running, &it.version));
        let found = found.filter(|_| !runs);
        let manual_result = self.update_ui.checking
            || self.update_ui.check_error.is_some()
            || self.update_ui.result.is_some();
        let use_looked = by_hand
            && !runs
            && (manual_result
                || (status.here.went_back.is_none() && status.here.skipped.is_none()));
        let stands = match &button {
            Some(going @ (Button::Updating { .. } | Button::GoingBack { .. })) => going.label(),
            None if asking => "Checking for updates…".to_owned(),
            None if use_looked => looked.to_owned(),
            Some(Button::Update { .. }) | None => status.stands(),
        };
        let trouble = match &button {
            Some(_) => false,
            None if asking => false,
            None if use_looked => looked_failed,
            None => status.has_trouble(),
        };
        let (check, can_check) = if self.can_retry_service_check() {
            (Some("Check again"), true)
        } else {
            (
                check.filter(|_| by_hand && found.is_none()),
                can_check_by_hand,
            )
        };
        Some(UpdateFace {
            stands,
            trouble,
            back: match &button {
                Some(Button::Updating { .. } | Button::GoingBack { .. }) => None,
                Some(Button::Update { .. }) | None => status.here.back.clone(),
            },
            offer: match button {
                Some(Button::Update { version }) => Some(version),
                _ => found.map(|release| release.version.clone()),
            },
            check,
            can_check,
            notes: match found {
                Some(release) => Some(release.url.clone()),
                None => status.offer.as_ref().and_then(|offer| offer.notes.clone()),
            },
            computers: status.exceptions(),
            linked_computers: status.linked_computers(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As in `a_font_change_measures_the_tabs_titles_again`, this comes back
    /// to the default typography, which is the whole process's.
    #[test]
    fn a_font_change_measures_the_button_again() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let status = serde_json::from_value(serde_json::json!({
            "here": {"running": "0.2.20"},
            "offer": {"version": "0.2.21"},
        }))
        .unwrap();
        drop(app.update_update_ui(Action::Stands(Box::new(status))));
        let measured = app.update_ui.face.chip.unwrap();
        assert!(measured.1 > 1.0);

        app.update_ui.face.chip = Some((measured.0, 1.0));
        let previous = crate::settings::AppSettings {
            interface_font_size: *crate::settings::INTERFACE_FONT_SIZE_RANGE.end(),
            ..app.settings.clone()
        };
        drop(app.synchronize_settings(&previous));
        assert_eq!(app.update_ui.face.chip, Some(measured));
    }
}
