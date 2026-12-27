//! How cagents' windows meet the window system: how their surfaces are
//! cleared, and how the window system ended a window that was already
//! running.

use crate::theme::{resolve_theme, shell_palette};
use cagents::settings::AppTheme;
use cosmic::app::cosmic::Cosmic;
use cosmic::iced;

/// What the shell of `window`, an application's only or first, starts from:
/// `app_theme`, so that not even its first frame shows another, and the
/// desktop's theme to follow from there.
///
/// Every cagents window opens through `iced::daemon` rather than libcosmic's
/// `app::run`, which does this for the applications that use it.
pub fn starting_core(window: iced::window::Id, app_theme: AppTheme) -> cosmic::Core {
    // Stock where the desktop saved none, as outside COSMIC. It is still the
    // system's, which the desktop portal can say more of.
    let desktop = resolve_theme(AppTheme::System, &cosmic::theme::system_preference());
    cosmic::theme::start_from(desktop);
    let mut core = cosmic::Core::default();
    core.set_main_window_id(Some(window));
    // Only now, as the core keeps the desktop's theme as the desktop has it.
    // From here each system theme takes the same attention tone and component
    // states as the stock ones.
    cosmic::theme::adjust_system_themes(shell_palette);
    cosmic::theme::start_from(resolve_theme(app_theme, core.system_theme()));
    core
}

/// Whether the active windowing backend is X11.
pub fn is_x11() -> bool {
    iced_winit::platform_specific::is_x11()
}

/// Whether the main application window should ask the window system for a
/// transparent surface.
///
/// - macOS uses an opaque window (`NSWindow` rounds and shadows it).
/// - Wayland keeps a transparent surface so client-side rounded corners and
///   frosted themes composite cleanly over what lies beneath.
/// - X11 uses an opaque (depth-24) visual unless the active theme itself
///   requires transparency: a 32-bit ARGB visual makes the X server redirect
///   the window offscreen and withhold `VisibilityNotify`, so a covered window
///   is never reported as occluded.
pub fn main_window_transparent() -> bool {
    select_window_transparent(
        cfg!(target_os = "macos"),
        is_x11(),
        cosmic::theme::active().transparent,
    )
}

pub(crate) fn select_window_transparent(
    is_macos: bool,
    is_x11: bool,
    theme_transparent: bool,
) -> bool {
    if is_macos {
        false
    } else if is_x11 {
        theme_transparent
    } else {
        true
    }
}

/// The style every cagents window is drawn with: libcosmic's, except that an
/// opaque window (macOS, or an opaque X11 visual) clears to the theme's
/// background.
///
/// libcosmic clears a window that isn't maximized to transparent, so its
/// rounded corners can show what lies beneath. cagents' macOS windows and
/// opaque X11 windows have no alpha channel to clip those corners, so
/// wherever nothing is drawn over the clear, a transparent clear would show
/// as black.
pub fn style<App: cosmic::Application>(
    shell: &Cosmic<App>,
    theme: &cosmic::Theme,
) -> iced::theme::Style {
    let style = shell.style(theme);
    if !select_window_transparent(cfg!(target_os = "macos"), is_x11(), theme.transparent) {
        iced::theme::Style {
            background_color: theme.cosmic().bg_color().into(),
            ..style
        }
    } else {
        style
    }
}
use iced_winit::winit::error::EventLoopError;

/// Lets SIGUSR2 take this process's graphics device away, to see that its
/// windows survive a driver reset without causing one. See "Losing the
/// graphics device" in docs/development.md.
#[cfg(feature = "development")]
pub fn lose_graphics_on_signal() -> std::io::Result<()> {
    extern "C" fn lose(_signal: libc::c_int) {
        iced_winit::graphics::compositor::request_device_loss();
    }

    // SAFETY: zero initialization plus an empty mask forms a valid sigaction,
    // and the handler only stores into a lock-free atomic.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_sigaction = lose as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        if libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()) == -1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Why the event loop stopped a window that had opened, as a clause a person
/// can read after "stopped: ". Anything other than an event loop error keeps
/// its own message.
pub fn stopped_reason(error: &(dyn std::error::Error + 'static)) -> String {
    let Some(iced::Error::EventLoop(inner)) = error.downcast_ref::<iced::Error>() else {
        return error.to_string();
    };
    match inner.downcast_ref::<EventLoopError>() {
        // The application asks winit to exit with status 0, so a failing
        // status comes from the backend. On Wayland it exits when flushing or
        // dispatching the display connection fails, with the failed call's
        // errno when it has one and 1 otherwise (see #3753 for a flush that
        // would only block). On X11 a lost server usually ends the process in
        // Xlib before this, so there the status means the poll failed.
        Some(EventLoopError::ExitFailure(code)) => {
            let lost = "the connection to the display server was lost";
            if *code > 1 {
                format!("{lost} ({})", std::io::Error::from_raw_os_error(*code))
            } else {
                lost.to_owned()
            }
        }
        _ => format!("the window system's event loop failed: {inner}"),
    }
}

/// Whether the window system shows popups as surfaces of their own, which
/// draw above everything the window draws, a browser page's native surface
/// included: on Wayland, and nowhere else.
pub fn popups_available() -> bool {
    iced_winit::platform_specific::popups_available()
}

/// Whether the compositor lets a popup already shown be moved: one that
/// can't must be closed instead, as moving it would end the connection.
pub fn popups_reposition() -> bool {
    iced_winit::platform_specific::popups_reposition()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::{
        app::Action,
        cosmic_config::CosmicConfigEntry,
        cosmic_theme::{Theme, ThemeMode, palette::Srgba},
        theme::ThemeType,
    };

    fn event_loop_error(error: EventLoopError) -> iced::Error {
        iced::Error::EventLoop(Box::new(error))
    }

    #[test]
    fn a_closed_display_connection_reads_as_lost_with_its_cause() {
        let reason = stopped_reason(&event_loop_error(EventLoopError::ExitFailure(libc::EPIPE)));
        assert_eq!(
            reason,
            format!(
                "the connection to the display server was lost ({})",
                std::io::Error::from_raw_os_error(libc::EPIPE)
            )
        );
    }

    #[test]
    fn a_failure_without_an_errno_does_not_invent_one() {
        let reason = stopped_reason(&event_loop_error(EventLoopError::ExitFailure(1)));
        assert_eq!(reason, "the connection to the display server was lost");
    }

    #[test]
    fn other_event_loop_errors_keep_their_detail() {
        let reason = stopped_reason(&event_loop_error(EventLoopError::RecreationAttempt));
        assert!(
            reason
                .starts_with("the window system's event loop failed: EventLoop can't be recreated"),
            "{reason}"
        );
    }

    #[test]
    fn errors_outside_the_event_loop_keep_their_message() {
        let error = std::io::Error::other("the daemon refused the window");
        assert_eq!(stopped_reason(&error), "the daemon refused the window");
    }

    #[test]
    fn wayland_keeps_transparent_windows_for_rounded_corners() {
        assert!(select_window_transparent(false, false, false));
        assert!(select_window_transparent(false, false, true));
    }

    #[test]
    fn x11_uses_an_opaque_visual_unless_the_theme_is_transparent() {
        assert!(!select_window_transparent(false, true, false));
        assert!(select_window_transparent(false, true, true));
    }

    #[test]
    fn macos_always_uses_an_opaque_window() {
        assert!(!select_window_transparent(true, false, false));
        assert!(!select_window_transparent(true, false, true));
    }

    /// An application that only shows the active theme.
    struct Shown(cosmic::Core);

    impl cosmic::Application for Shown {
        type Executor = cosmic::executor::Default;
        type Flags = ();
        type Message = ();
        const APP_ID: &'static str = "dev.cagents.Cagents.ThemeTest";

        fn init(core: cosmic::Core, (): ()) -> (Self, cosmic::app::Task<()>) {
            (Self(core), cosmic::app::Task::none())
        }
        fn core(&self) -> &cosmic::Core {
            &self.0
        }
        fn core_mut(&mut self) -> &mut cosmic::Core {
            &mut self.0
        }
        fn view(&self) -> cosmic::Element<'_, ()> {
            cosmic::widget::text("").into()
        }
    }

    const THEME_TEST: &str = "CAGENTS_STARTING_THEME_TEST";

    /// Runs the test called `name` in a process of its own, and says whether
    /// this is that process. The active theme is the process's, and the
    /// desktop's is read from the person's configuration, here an empty one.
    fn alone(name: &str) -> bool {
        if std::env::var_os(THEME_TEST).is_some() {
            return true;
        }
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("window_system::tests::{name}"),
                "--nocapture",
            ])
            .env(THEME_TEST, "1")
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path())
            .env("XDG_STATE_HOME", root.path())
            .env("XDG_DATA_DIRS", root.path())
            .env_remove("HOST_XDG_CONFIG_HOME")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-session-bus", root.path().display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    fn accent(theme: &cosmic::Theme) -> Srgba {
        theme.cosmic().accent_color()
    }

    /// The accent of the desktop's `theme` as cagents shows it.
    fn shown(theme: &Theme) -> Srgba {
        shell_palette(theme.clone()).accent_color()
    }

    fn told_of(theme: &Theme) -> cosmic::Action<()> {
        cosmic::Action::Cosmic(Action::SystemThemeChange(
            vec!["accent"],
            cosmic::Theme::system(std::sync::Arc::new(theme.clone())),
        ))
    }

    fn follow_the_desktop(core: &cosmic::Core) -> cosmic::Action<()> {
        cosmic::Action::Cosmic(Action::AppThemeChange(resolve_theme(
            AppTheme::System,
            core.system_theme(),
        )))
    }

    #[test]
    fn a_window_keeps_the_desktop_theme_it_is_told_of_while_it_starts() {
        if !alone("a_window_keeps_the_desktop_theme_it_is_told_of_while_it_starts") {
            return;
        }
        let mode = ThemeMode {
            is_dark: true,
            auto_switch: false,
        };
        mode.write_entry(&ThemeMode::config().unwrap()).unwrap();
        let config = Theme::dark_config().unwrap();
        Theme::dark_default()
            .with_accent(Srgba::new(0.9, 0.2, 0.6, 1.0))
            .write_entry(&config)
            .unwrap();
        // As saved, in which colors are rounded.
        let desktop = Theme::get_entry(&config).unwrap();
        assert_ne!(desktop.accent_color(), accent(&cosmic::theme::active()));

        let core = starting_core(iced::window::Id::unique(), AppTheme::System);
        assert_eq!(accent(&cosmic::theme::active()), shown(&desktop));
        assert_eq!(accent(core.system_theme()), desktop.accent_color());

        // The application asks to follow the desktop, whose theme changes
        // before that is done. Nothing tells of the change again.
        let follow = follow_the_desktop(&core);
        let (mut shell, _) = Cosmic::<Shown>::init((core, ()));
        let changed = Theme::dark_default().with_accent(Srgba::new(0.2, 0.8, 0.4, 1.0));
        let _ = shell.update(told_of(&changed));
        let _ = shell.update(follow);
        assert_eq!(accent(&cosmic::theme::active()), shown(&changed));
    }

    #[test]
    fn a_window_follows_a_desktop_that_saved_no_theme() {
        if !alone("a_window_follows_a_desktop_that_saved_no_theme") {
            return;
        }
        let follows = || matches!(cosmic::theme::active_type(), ThemeType::System { .. });
        let core = starting_core(iced::window::Id::unique(), AppTheme::System);
        assert!(follows());

        let follow = follow_the_desktop(&core);
        let (mut shell, _) = Cosmic::<Shown>::init((core, ()));
        let _ = shell.update(follow);
        assert!(follows());

        let changed = Theme::dark_default().with_accent(Srgba::new(0.2, 0.8, 0.4, 1.0));
        let _ = shell.update(told_of(&changed));
        assert_eq!(accent(&cosmic::theme::active()), shown(&changed));
    }

    #[test]
    fn a_window_starts_in_the_theme_chosen_for_it() {
        if !alone("a_window_starts_in_the_theme_chosen_for_it") {
            return;
        }
        let core = starting_core(iced::window::Id::unique(), AppTheme::Light);
        assert!(!cosmic::theme::is_dark());
        assert!(core.system_theme().cosmic().is_dark);
    }
}
