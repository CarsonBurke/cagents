//! What a device does with this account's programs, the terminals and chats it
//! runs included, once the last connection to it ends, and the press that has
//! it keep them running. The reconnect screen offers it among what it says of
//! a device; a device window does once something runs there that would end.

use super::*;
use crate::device::lingering::{self, AfterDisconnect};

pub(super) const KEEP_ID: &str = "device-programs.keep";

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum Programs {
    /// It hasn't said, or can't.
    #[default]
    Unknown,
    Kept,
    Stopped,
    /// It stops them, and was asked not to.
    Asking,
    /// It stops them, and why it couldn't be told not to.
    Refused(String),
}

/// This device window's own device.
#[derive(Debug, Default)]
pub(super) struct State {
    /// The connection open now asked what it does with programs, and an
    /// answer came or is on its way.
    asked: bool,
    programs: Programs,
    dismissed: bool,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// What the device does with programs, or `None` when no answer came.
    Answered(Option<AfterDisconnect>),
    /// The offer was dismissed before, in this window or another.
    LeftAsIs,
    Keep,
    Kept(Result<(), String>),
    CopyCommand(String),
    Dismiss,
}

impl Cagents {
    /// Asks this window's device what it does with programs, once something
    /// runs there for it to stop, beside the start rather than before it. An
    /// answer lasts for the connection, and for the window once the device
    /// keeps them; without one, the next start asks again.
    pub(super) fn work_runs(&mut self, card: CardId) -> Task<Message> {
        let state = &self.device_programs_ui;
        if state.asked
            || state.dismissed
            || state.programs != Programs::Unknown
            || self.card_device(card) != crate::device::DeviceKey::Primary
        {
            return Task::none();
        }
        let Some(device) = crate::device::selected() else {
            return Task::none();
        };
        self.device_programs_ui.asked = true;
        cosmic::iced::Task::future(async move {
            tokio::task::spawn_blocking(move || {
                let left = crate::device::registry()
                    .primary()
                    .device_id()
                    .is_some_and(lingering::left_as_is);
                if left {
                    Action::LeftAsIs
                } else {
                    Action::Answered(lingering::after_disconnect(&device.name))
                }
            })
            .await
            .unwrap_or(Action::Answered(None))
        })
        .map(|action| cosmic::Action::App(Message::DevicePrograms(action)))
    }

    /// The next connection may ask anew.
    pub(super) fn device_programs_connection_lost(&mut self) {
        self.device_programs_ui.asked = false;
    }

    pub(super) fn update_device_programs(&mut self, action: Action) -> Task<Message> {
        let state = &mut self.device_programs_ui;
        match action {
            Action::Answered(None) => {
                state.asked = false;
                Task::none()
            }
            Action::Answered(Some(after)) => {
                if state.programs == Programs::Unknown && !state.dismissed {
                    state.programs = match after {
                        AfterDisconnect::Kept => Programs::Kept,
                        AfterDisconnect::Stopped => Programs::Stopped,
                        AfterDisconnect::Unclear => Programs::Unknown,
                    };
                }
                Task::none()
            }
            Action::LeftAsIs => {
                state.dismissed = true;
                Task::none()
            }
            Action::Keep => {
                if !matches!(state.programs, Programs::Stopped | Programs::Refused(_)) {
                    return Task::none();
                }
                let Some(device) = crate::device::selected() else {
                    return Task::none();
                };
                state.programs = Programs::Asking;
                cosmic::task::future(async move {
                    Message::DevicePrograms(Action::Kept(
                        tokio::task::spawn_blocking(move || lingering::keep_programs(&device.name))
                            .await
                            .unwrap_or_else(|error| Err(error.to_string())),
                    ))
                })
            }
            Action::Kept(Ok(())) => {
                state.programs = Programs::Kept;
                if let Some(device) = crate::device::selected() {
                    self.status = Some(TransientNotice::success(
                        Raised::Asked,
                        format!(
                            "Your programs on {} now keep running after you disconnect.",
                            device.name
                        ),
                    ));
                }
                Task::none()
            }
            Action::Kept(Err(reason)) => {
                state.programs = Programs::Refused(reason);
                Task::none()
            }
            Action::CopyCommand(command) => {
                chat_ui::invalidate_copy_intent();
                iced::clipboard::write(command).map(cosmic::Action::App)
            }
            Action::Dismiss => {
                if state.programs == Programs::Asking {
                    return Task::none();
                }
                state.programs = Programs::Unknown;
                state.dismissed = true;
                cosmic::iced::Task::future(async {
                    let _ = tokio::task::spawn_blocking(|| {
                        let Some(id) = crate::device::registry().primary().device_id() else {
                            return;
                        };
                        if let Err(error) = lingering::leave_as_is(id) {
                            tracing::warn!(%error, "a dismissed offer will be made again");
                        }
                    })
                    .await;
                })
                .discard()
            }
        }
    }

    /// The offer to keep what runs on this window's device running, while it
    /// is open.
    pub(super) fn device_programs_banner(&self) -> Option<Element<'_, Message>> {
        let programs = &self.device_programs_ui.programs;
        if matches!(programs, Programs::Unknown | Programs::Kept) {
            return None;
        }
        let device = &crate::device::selected()?.name;
        let enabled = !self.modal_is_open();
        let dismiss = crate::ui_controls::icon_button(Icon::Close, "Dismiss")
            .id(widget::Id::new("device-programs.dismiss"))
            .name(format!("Dismiss the offer for {device}"))
            .on_press_maybe(
                (enabled && *programs != Programs::Asking)
                    .then_some(Message::DevicePrograms(Action::Dismiss)),
            );
        Some(
            widget::container(offer(
                device,
                programs,
                enabled.then_some(Message::DevicePrograms(Action::Keep)),
                &|command| Message::DevicePrograms(Action::CopyCommand(command)),
                Some(dismiss.into()),
                design::dialog_base,
            ))
            .padding(space::M)
            .width(Length::Fill)
            .class(cosmic::theme::Container::Dialog(false))
            .into(),
        )
    }
}

/// Asks whether `device`, which stops programs, is to keep them running, and
/// says what that changes, or why it couldn't be done.
pub(super) fn offer<'a, M: Clone + 'static>(
    device: &str,
    programs: &'a Programs,
    keep: Option<M>,
    copy: &dyn Fn(String) -> M,
    dismiss: Option<Element<'a, M>>,
    surface: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'a, M> {
    // Whatever kept it from being done may have passed, so it can be pressed
    // again after a refusal.
    let asking = *programs == Programs::Asking;
    let question = widget::row::with_children(vec![
        widget::container(design::heading(format!(
            "Let your programs keep running on {device} after you disconnect?"
        )))
        .width(Length::Fill)
        .into(),
        crate::ui_controls::button::secondary("Let them keep running")
            .id(widget::Id::new(KEEP_ID))
            .name(format!(
                "Let your programs keep running on {device} after you disconnect"
            ))
            .on_press_maybe(keep.filter(|_| !asking))
            .into(),
    ])
    .push_maybe(dismiss)
    .spacing(space::S)
    .align_y(Alignment::Center);
    let mut rows: Vec<Element<'a, M>> = vec![question.into()];
    match programs {
        Programs::Refused(reason) => rows.extend(reason_rows(reason, copy, surface)),
        _ => rows.extend([
            design::caption(format!(
                "Now {device} stops them, your terminals and chats included, soon after your last connection to it ends. Letting them keep running also starts those set to start with your account when {device} starts. The button runs this there:"
            ))
            .into(),
            command_line(lingering::COMMAND, copy, surface),
        ]),
    }
    widget::column::with_children(rows).spacing(space::S).into()
}

/// `reason`, with a command it ends by naming on a line of its own.
pub(super) fn reason_rows<'a, M: Clone + 'static>(
    reason: &'a str,
    copy: &dyn Fn(String) -> M,
    surface: fn(&cosmic::Theme) -> iced::Color,
) -> Vec<Element<'a, M>> {
    let Some(trailing) = command_text::trailing_command(reason) else {
        return vec![design::body(reason).into()];
    };
    let mut rows = Vec::new();
    if let Some(prose) = trailing.prose {
        rows.push(design::body(prose).into());
    }
    rows.push(command_line(trailing.command, copy, surface));
    rows
}

/// `command`, with a button that copies it.
fn command_line<'a, M: Clone + 'static>(
    command: &'a str,
    copy: &dyn Fn(String) -> M,
    surface: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'a, M> {
    command_text::command_row(
        command,
        crate::interaction::tooltip(
            crate::ui_controls::icon_button(Icon::Copy, format!("Copy the command {command}"))
                .compact()
                .on_press(copy(command.to_owned())),
            "Copy command",
        ),
        surface,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window on a device that stops programs offers to have it keep them,
    /// and leaves it alone once that is dismissed.
    #[test]
    fn a_device_window_offers_to_keep_programs_until_it_is_dismissed() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_PROGRAMS";
        const TEST: &str = "app::device_programs_ui::tests::a_device_window_offers_to_keep_programs_until_it_is_dismissed";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("runtime");
            std::fs::create_dir(&runtime).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_RUNTIME_DIR", &runtime)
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
        }
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = CardId::new();
        // This computer keeps its own programs; there is nothing to ask.
        drop(app.work_runs(card));
        assert!(!app.device_programs_ui.asked);

        crate::device::save(crate::device::Device {
            name: "build-host".into(),
            host: "fixture-device".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("build-host")).unwrap();
        assert!(app.device_programs_banner().is_none());
        drop(app.work_runs(card));
        assert!(app.device_programs_ui.asked);
        assert!(app.device_programs_banner().is_none());

        drop(app.update_device_programs(Action::Answered(Some(AfterDisconnect::Stopped))));
        assert!(app.device_programs_banner().is_some());
        drop(app.update_device_programs(Action::Keep));
        assert_eq!(app.device_programs_ui.programs, Programs::Asking);
        // It can't be put aside before the device has answered.
        drop(app.update_device_programs(Action::Dismiss));
        assert_eq!(app.device_programs_ui.programs, Programs::Asking);
        drop(app.update_device_programs(Action::Kept(Err("refused".into()))));
        assert_eq!(
            app.device_programs_ui.programs,
            Programs::Refused("refused".into())
        );

        drop(app.update_device_programs(Action::Dismiss));
        assert!(app.device_programs_banner().is_none());
        // Neither an answer still on its way nor a new connection brings it
        // back.
        drop(app.update_device_programs(Action::Answered(Some(AfterDisconnect::Stopped))));
        assert!(app.device_programs_banner().is_none());
        app.device_programs_connection_lost();
        drop(app.work_runs(card));
        assert!(!app.device_programs_ui.asked);
    }

    #[test]
    fn only_a_question_without_an_answer_is_asked_again() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut answer = |answer| {
            app.device_programs_ui = State {
                asked: true,
                ..State::default()
            };
            drop(app.update_device_programs(Action::Answered(answer)));
            assert!(app.device_programs_banner().is_none());
            let answered = app.device_programs_ui.asked;
            app.device_programs_connection_lost();
            (answered, app.device_programs_ui.programs == Programs::Kept)
        };
        assert_eq!(answer(None), (false, false));
        // Whoever is signed in there now may leave, so a new connection asks.
        assert_eq!(answer(Some(AfterDisconnect::Unclear)), (true, false));
        assert_eq!(answer(Some(AfterDisconnect::Kept)), (true, true));
    }

    #[test]
    fn programs_that_are_kept_need_no_offer() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.device_programs_ui.programs = Programs::Asking;
        drop(app.update_device_programs(Action::Kept(Ok(()))));
        assert_eq!(app.device_programs_ui.programs, Programs::Kept);
        assert!(app.device_programs_banner().is_none());
    }
}
