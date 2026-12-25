// Keep this owned workspace binary fresh when switching a shared Cargo cache
// between worktrees, without invalidating third-party dependencies.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

cagents::stamp_version!();
cagents::test_binary_setup!();

mod app;
mod launch;
mod preferences;

use clap::Parser;
use cosmic::{Core, app::cosmic::Cosmic, iced};
use std::{io::IsTerminal, path::PathBuf};

#[cfg(feature = "development")]
pub const APPLICATION_ID: &str = "io.github.cagents.ceditor.Development";
#[cfg(not(feature = "development"))]
pub const APPLICATION_ID: &str = "io.github.cagents.ceditor";

#[cfg(feature = "development")]
const PRODUCT: &str = "ceditor-development";
#[cfg(not(feature = "development"))]
const PRODUCT: &str = "ceditor";
/// `ceditor` emits no events of its own; every diagnostic it has comes from
/// the shared library, so that target is the one that has to be enabled. The
/// UI binary uses the same default.
const DEFAULT_LOG_FILTER: &str = "cagents=info,warn";

/// Native file editor and Git diff viewer with optional shared review alerts.
#[derive(Parser)]
#[command(
    version = cagents::version(),
    about,
    after_help = "Open existing files or folders; FILE:LINE[:COLUMN] puts the caret there. With no paths, restore saved tabs or browse the current directory. While ceditor is open, a later launch opens its paths there and raises its window instead of starting another editor.\nCtrl+T or Ctrl+N creates an untitled note; Ctrl+O opens a file; Ctrl+Shift+O opens a folder; Ctrl+S saves (or save-as for untitled notes); Ctrl+W closes a tab.\nCtrl+F finds in the open file; Ctrl+H finds and replaces; Ctrl+P opens the quick-open palette; Ctrl+Space requests language-server completions.\nSettings and language-server configuration are independent of cagents."
)]
struct Arguments {
    /// Existing files or directories to open, each in its own tab
    paths: Vec<PathBuf>,
    /// Open the paths in a window of their own and wait until it closes, as
    /// `EDITOR` requires. It closes with its last tab, doesn't reopen or save
    /// the saved tabs, and later launches don't open anything in it
    #[arg(long, short = 'w', visible_alias = "wait")]
    new_instance: bool,
    /// Print the independent settings file path without opening a window
    #[arg(long)]
    settings_path: bool,
    #[arg(long, hide = true)]
    notification_window: Option<String>,
}

fn main() -> std::process::ExitCode {
    if let Some(code) = cagents::file_read::hook() {
        return code;
    }
    // `ceditor` previews documents through the same helper, and the helper is
    // whichever executable is running, so this binary answers the internal
    // `--internal-render-page` mode too. It comes before diagnostics because
    // the helper's stdout carries a binary page frame that any log line would
    // corrupt. As in cagents-ui, the mode stays out of the usage text: it is
    // a calling convention between two copies of one binary, not a feature.
    if let Some(code) = cagents_ui_kit::document_render::hook() {
        return code;
    }
    let arguments = Arguments::parse();
    if arguments.settings_path {
        return match settings_path() {
            Ok(path) => {
                println!("{}", path.display());
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{PRODUCT}: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // Diagnostics precede ordinary UI startup: a panic in a render or
    // worker thread used to take the window with it and leave nothing behind
    // in ceditor's data directory.
    cagents::instance::install_panic_hook(PRODUCT);
    cagents::instance::install_tracing(PRODUCT, DEFAULT_LOG_FILTER);
    cagents::github::polling::share_cooldowns();
    let result = run(arguments);
    if result.is_err() {
        cagents::instance::report_startup_failure();
    }
    cagents::diagnostics::record(cagents::diagnostics::Event::Exit {
        success: result.is_ok(),
    });
    match result {
        Ok(code) => code,
        Err(error) => {
            // Returning the `Result` from `main` instead would render the
            // error with `Debug`, which quotes the message and escapes its
            // newlines; every failure here is meant for a person to read.
            eprintln!("{PRODUCT}: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn settings_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    Ok(directories::ProjectDirs::from("io", "cagents", PRODUCT)
        .ok_or("ceditor configuration directory is unavailable")?
        .config_dir()
        .join("settings.toml"))
}

fn run(arguments: Arguments) -> Result<std::process::ExitCode, Box<dyn std::error::Error>> {
    use std::os::unix::process::CommandExt;
    if let Some(executable) = cagents::control::staged_editor_executable()? {
        let mut command = std::process::Command::new(executable);
        command.args(std::env::args_os().skip(1));
        return Err(command.exec().into());
    }
    let settings_path = settings_path()?;
    let cwd = std::env::current_dir()?;
    let (targets, refused) = launch::find_targets(&arguments.paths, &cwd);
    for reason in &refused {
        eprintln!("{PRODUCT}: {reason}");
    }
    if targets.is_empty() && !refused.is_empty() {
        // Without its paths the launch would open the saved tabs, or raise
        // the open window, as if nothing had been named. It is a mistyped
        // name rather than a failed start, so it isn't recorded as one.
        let _ = cagents::instance::report_ui_startup(&Err(refused.join("\n")));
        return Ok(std::process::ExitCode::FAILURE);
    }
    let request = launch::Request::from_environment(targets);
    let mode = if arguments.new_instance {
        launch::Mode::Apart
    } else if arguments.notification_window.is_some() {
        // A review alert reopens the window it was shown in, which must be
        // a window of its own.
        launch::Mode::Alongside
    } else {
        launch::Mode::Join
    };
    // Held until the window closes: it keeps the saved tabs this editor's.
    let instance = match launch::start(PRODUCT, &settings_path, &request, mode) {
        launch::Launch::Forwarded => {
            // A launcher waiting on the window hears it is ready: the
            // running editor has the request and raises its window.
            let _ = cagents::instance::report_ui_startup(&Ok(()));
            if let Some(note) = launch::handed_over_note(
                !request.targets.is_empty(),
                std::io::stderr().is_terminal(),
            ) {
                eprintln!("{PRODUCT}: {note}");
            }
            return Ok(std::process::ExitCode::SUCCESS);
        }
        launch::Launch::Run(instance) => instance,
    };
    cagents::worktree_cleanup::prepare_standalone_editor_protection();
    if let Some(dirs) = directories::ProjectDirs::from("io", "cagents", PRODUCT) {
        cagents_ui_kit::editor::unsaved::keep_in(dirs.data_dir().join("unsaved-edits"));
    }
    // The editor that keeps the saved tabs reopens at the size it closed at.
    // The editor reads the rest of the session as it starts; an unreadable
    // one is reported there.
    let saved_window = instance
        .owns_session
        .then(|| preferences::load_session(&settings_path).ok()?.window)
        .flatten();
    let (window_size, window_maximized) = app::opening_window(saved_window);
    let flags = app::Flags {
        notification_window: arguments.notification_window,
        closes_with_tabs: arguments.new_instance && !request.targets.is_empty(),
        targets: request.targets,
        settings_path,
        owns_session: instance.owns_session,
        launch_requests: instance.requests.clone(),
        launch_notice: instance.notice.clone(),
        protect_folders: cagents::worktree_cleanup::complete_standalone_editor_protection,
        window: (window_size, window_maximized),
    };
    type Shell = Cosmic<app::Editor>;
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    iced::daemon(
        move || {
            let mut window_settings = iced::window::Settings {
                icon: Some(cagents_ui_kit::ui_controls::ceditor_window_icon()),
                size: window_size,
                maximized: window_maximized,
                min_size: Some(app::MINIMUM_WINDOW_SIZE),
                decorations: false,
                transparent: true,
                resize_border: 8,
                exit_on_close_request: false,
                ..Default::default()
            };
            window_settings.platform_specific.application_id = APPLICATION_ID.to_owned();
            let (window, open) = iced::window::open(window_settings);
            let mut core = Core::default();
            core.set_main_window_id(Some(window));
            let (shell, initialize) = Shell::init((core, flags.clone()));
            (
                shell,
                iced::Task::batch([
                    open.map(|_| cosmic::Action::App(app::Message::StartupWindowOpened)),
                    initialize,
                ]),
            )
        },
        Shell::update,
        Shell::view,
    )
    .subscription(Shell::subscription)
    .title(Shell::title)
    .style(Shell::style)
    .theme(Shell::theme)
    .scale_factor(Shell::scale_factor)
    .settings(iced::Settings {
        id: Some(APPLICATION_ID.to_owned()),
        default_font: cosmic::font::default(),
        default_text_size: iced::Pixels(14.0),
        antialiasing: true,
        is_daemon: false,
        ..Default::default()
    })
    .run()?;
    drop(instance);
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_is_asked_for_by_any_of_its_names() {
        for flag in ["--new-instance", "--wait", "-w"] {
            let arguments = Arguments::try_parse_from(["ceditor", flag, "a.rs"]).unwrap();
            assert!(arguments.new_instance, "{flag}");
            assert_eq!(arguments.paths, [PathBuf::from("a.rs")]);
        }
        let plain = Arguments::try_parse_from(["ceditor", "a.rs"]).unwrap();
        assert!(!plain.new_instance);
    }
}
