//! `cagents daemon boot`: start the daemon when the computer boots, before
//! and without a graphical login, through a systemd user unit.
//!
//! The graphical-login autostart entry the installer registers starts the
//! daemon only once someone logs in to a desktop. A machine reached over SSH,
//! or one that rebooted with no one at its screen, never runs it, so its
//! sessions wait for a window. The unit runs the same `cagents daemon start`
//! at boot. The autostart entry, a window, and any other `daemon start` then
//! find the daemon running and start nothing: the daemon's lock admits one.
//!
//! The user manager runs at boot only for a user with lingering enabled, so
//! `enable` says when it is not and how to turn it on.
//!
//! `enable --resume-sessions` also turns on this computer's
//! `resume_sessions_after_reboot` setting, the daemon's own resume of what an
//! earlier boot left stopped, which a window's Settings can only change on
//! the computer the window runs on.
use super::*;
use std::{
    fs::File,
    os::unix::{ffi::OsStrExt, fs::FileTypeExt},
    path::{Path, PathBuf},
    process::Command,
};

/// The unit's name, beside the application ID its autostart entry uses.
const UNIT: &str = "dev.cagents.Cagents.Daemon.service";

pub(super) fn execute(command: BootCommand) -> Result<CommandOutput, AppError> {
    if !cfg!(target_os = "linux") {
        return Err(AppError::new(
            "daemon_boot",
            "Starting the background service at boot uses a systemd user unit, which only Linux has",
        ));
    }
    if cagents::instance::IS_DEVELOPMENT {
        return Err(AppError::new(
            "daemon_boot",
            "A development build's background service starts with the development runner; install a release to start it at boot",
        ));
    }
    let unit = unit_path()?;
    match command {
        BootCommand::Enable {
            resume_sessions,
            no_resume_sessions,
        } => enable(
            &unit,
            (resume_sessions || no_resume_sessions).then_some(resume_sessions),
        ),
        BootCommand::Disable => disable(&unit),
        BootCommand::Status => Ok(status_output(&unit, &read_status(&unit)?)),
    }
}

/// What decides whether the daemon starts at boot.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Status {
    /// A unit this command wrote is where the user manager reads it.
    installed: bool,
    /// A file this command does not manage occupies the unit's name.
    foreign: Option<PathBuf>,
    /// The user manager starts it with `default.target`.
    enabled: bool,
    /// Failure to verify the manager's fragment or the default target.
    systemd_error: Option<String>,
    /// The user manager itself starts at boot, before any login.
    linger: Option<bool>,
    /// The `cagents` the unit runs.
    program: Option<PathBuf>,
    /// Whether this computer's settings resume stopped sessions when it
    /// starts, or why that could not be read.
    resume_sessions: Result<bool, String>,
}

fn settings_path() -> Result<PathBuf, AppError> {
    cagents::instance::settings_path()
        .ok_or_else(|| AppError::new("settings", "No settings directory is available"))
}

/// The unit's first line, by which `disable` and the uninstallers know a unit
/// file of this name is one this command wrote. install.sh and
/// packaging/cagents-uninstall compare against the same text.
const HEADER: &str =
    "# Installed by `cagents daemon boot enable`; `cagents daemon boot disable` removes it.";

/// What sits at the unit's path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UnitFile {
    Absent,
    /// A unit this command wrote, with its contents.
    Ours(String),
    /// Anything else: another unit by the same name, or a link to one.
    Foreign,
}

fn unit_file(unit: &Path) -> Result<UnitFile, AppError> {
    let metadata = match std::fs::symlink_metadata(unit) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(UnitFile::Absent),
        Err(error) => {
            return Err(AppError::new(
                "daemon_boot",
                format!("Cannot read {}: {error}", unit.display()),
            ));
        }
    };
    if !metadata.is_file() {
        return Ok(UnitFile::Foreign);
    }
    let contents = std::fs::read_to_string(unit).map_err(|error| {
        AppError::new(
            "daemon_boot",
            format!("Cannot read {}: {error}", unit.display()),
        )
    })?;
    Ok(classify(contents))
}

fn classify(contents: String) -> UnitFile {
    if contents.lines().next() == Some(HEADER) {
        UnitFile::Ours(contents)
    } else {
        UnitFile::Foreign
    }
}

fn foreign(unit: &Path) -> AppError {
    AppError::new(
        "daemon_boot",
        format!(
            "{} was not written by `cagents daemon boot enable`, so it is left as it is; move it aside to let cagents manage starting at boot",
            unit.display()
        ),
    )
}

/// Installs and enables the unit, first setting whether sessions resume when
/// this computer starts if `resume_sessions` says.
fn enable(unit: &Path, resume_sessions: Option<bool>) -> Result<CommandOutput, AppError> {
    let previous = match unit_file(unit)? {
        UnitFile::Foreign => return Err(foreign(unit)),
        UnitFile::Ours(contents) => Some(contents),
        UnitFile::Absent => None,
    };
    let launch = stable_program()?;
    let contents = render(&launch)?;
    if let Launch::Starter(starter) = &launch {
        ensure_starter(starter)?;
    }
    // Saved before the unit, so a settings file it cannot save leaves the
    // unit as it was. The setting stands on its own, so a unit that then
    // fails leaves it saved, as the error says.
    if let Some(enabled) = resume_sessions {
        let path = settings_path()?;
        cagents::settings::save_resume_sessions_after_reboot(&path, enabled).map_err(|error| {
            AppError::new(
                "settings",
                format!("Cannot save {}: {error}", path.display()),
            )
        })?;
    }
    install(unit, previous, &contents).map_err(|mut error| {
        if let Some(enabled) = resume_sessions {
            error.message = format!(
                "{}. Resuming chats when this computer starts is {} all the same",
                error.message,
                if enabled { "on" } else { "off" }
            );
        }
        error
    })
}

/// Writes and enables the unit, restoring `previous` if the user manager
/// would not read it.
fn install(
    unit: &Path,
    previous: Option<String>,
    contents: &str,
) -> Result<CommandOutput, AppError> {
    write_unit(unit, contents)?;
    if let Err(error) = systemctl(&["daemon-reload"]).and_then(|()| check_unit_is_read(unit)) {
        // Leave things as they were, rather than a unit nothing reads.
        match &previous {
            Some(previous) => drop(write_unit(unit, previous)),
            None => drop(std::fs::remove_file(unit)),
        }
        let _ = systemctl(&["daemon-reload"]);
        return Err(error);
    }
    systemctl(&["enable", UNIT]).map_err(|error| {
        AppError::new(
            "daemon_boot",
            format!(
                "{} is installed but not enabled: {}",
                unit.display(),
                error.message
            ),
        )
    })?;
    Ok(status_output(unit, &read_status(unit)?))
}

fn write_unit(unit: &Path, contents: &str) -> Result<(), AppError> {
    let parent = unit.parent().expect("a unit path has a directory");
    std::fs::create_dir_all(parent).map_err(|error| {
        AppError::new(
            "daemon_boot",
            format!("Cannot create {}: {error}", parent.display()),
        )
    })?;
    // Written whole, synced, then renamed into place and synced, so the user
    // manager never reads half a unit and a power cut does not lose it.
    let staged = parent.join(format!(".{UNIT}.{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut file = File::create(&staged)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&staged, unit)?;
        File::open(parent)?.sync_all()
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        AppError::new(
            "daemon_boot",
            format!("Cannot write {}: {error}", unit.display()),
        )
    })
}

/// The fragment the active manager resolves for this name. A shell's
/// configuration root need not match the one its user manager uses.
fn manager_fragment() -> Result<Option<PathBuf>, AppError> {
    let output = systemctl_output(&["show", "--property=FragmentPath", "--value", UNIT])?;
    let loaded = output.strip_suffix(b"\n").unwrap_or(&output);
    if loaded.is_empty() {
        return Ok(None);
    }
    let loaded = PathBuf::from(std::ffi::OsStr::from_bytes(loaded));
    if !loaded.is_absolute() {
        return Err(AppError::new(
            "daemon_boot",
            "The systemd user manager did not report an absolute unit path",
        ));
    }
    Ok(Some(loaded))
}

fn resolves_to(path: &Path, unit: &Path) -> bool {
    unit.canonicalize()
        .is_ok_and(|unit| path.canonicalize().is_ok_and(|path| path == unit))
}

fn check_unit_is_read(unit: &Path) -> Result<(), AppError> {
    let loaded = manager_fragment()?;
    if loaded
        .as_deref()
        .is_some_and(|loaded| resolves_to(loaded, unit))
    {
        return Ok(());
    }
    let directory = unit.parent().expect("a unit path has a directory");
    Err(AppError::new(
        "daemon_boot",
        match loaded {
            None => format!(
                "Your systemd user manager does not read units from {}, so it could not start the background service at boot. It reads ~/.config/systemd/user unless its own XDG_CONFIG_HOME says otherwise; run this with the XDG_CONFIG_HOME it uses",
                directory.display()
            ),
            Some(loaded) => format!(
                "Your systemd user manager loads {UNIT} from {}, not {}; remove that unit first",
                loaded.display(),
                unit.display()
            ),
        },
    ))
}

/// The manager's persistent enablement links can live outside the fragment's
/// search path. Older systemd versions report system links from GetUnitFileLinks,
/// so also check the user manager's unit search directories.
fn manager_boot_links(wanted_by: &Path) -> (impl Iterator<Item = PathBuf> + '_, bool) {
    fn paths<T: serde::de::DeserializeOwned>(verb: &str, arguments: &[&str]) -> Option<T> {
        #[derive(serde::Deserialize)]
        struct Reply<T> {
            r#type: String,
            data: T,
        }
        let mut command = Command::new("busctl");
        command
            .args(["--user", "--json=short", "--timeout=2s", verb])
            .args([
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
            ])
            .args(arguments)
            .stdin(Stdio::null());
        // Prefer the bus in systemctl's runtime directory over a session
        // address inherited from another login.
        let runtime_bus = || {
            std::env::var_os("XDG_RUNTIME_DIR")
                .and_then(|runtime| Path::new(&runtime).join("bus").metadata().ok())
                .is_some_and(|metadata| metadata.file_type().is_socket())
        };
        let output = if let Some(address) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
            .filter(|address| !address.is_empty() && runtime_bus())
        {
            command
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .output()
                .ok()
                .filter(|output| output.status.success())
                .or_else(|| {
                    command
                        .env("DBUS_SESSION_BUS_ADDRESS", address)
                        .output()
                        .ok()
                })?
        } else {
            command.output().ok()?
        };
        if !output.status.success() {
            return None;
        }
        let reply = serde_json::from_slice::<Reply<T>>(&output.stdout).ok()?;
        (reply.r#type == "as").then_some(reply.data)
    }

    let [links] = paths::<[Vec<PathBuf>; 1]>("call", &["GetUnitFileLinks", "sb", UNIT, "false"])
        .unwrap_or_default();
    let directories = paths::<Vec<PathBuf>>("get-property", &["UnitPath"]);
    // An override without the default search paths can also hide the config
    // root from UnitPath. Check the service environment as a candidate since
    // an imported variable can differ from the manager's own environment.
    let environment = paths::<Vec<String>>("get-property", &["Environment"]).unwrap_or_default();
    let absolute = |name| {
        environment
            .iter()
            .filter_map(|entry| entry.strip_prefix(name).map(Path::new))
            .find(|path| path.is_absolute())
    };
    let config = absolute("XDG_CONFIG_HOME=")
        .map(Path::to_owned)
        .or_else(|| absolute("HOME=").map(|home| home.join(".config")));
    let queried = !links.is_empty() || directories.is_some() || config.is_some();
    (
        links.into_iter().chain(
            directories
                .unwrap_or_default()
                .into_iter()
                .chain(config.map(|root| root.join("systemd/user")))
                .map(move |directory| directory.join(wanted_by)),
        ),
        queried,
    )
}

fn remove_owned_link(link: &Path, unit: &Path) -> Result<bool, AppError> {
    if !link.is_symlink() || !resolves_to(link, unit) {
        return Ok(false);
    }
    std::fs::remove_file(link).map_err(|error| {
        AppError::new(
            "daemon_boot",
            format!("Cannot remove {}: {error}", link.display()),
        )
    })?;
    Ok(true)
}

fn disable(unit: &Path) -> Result<CommandOutput, AppError> {
    let mut warnings = Vec::new();
    let file = unit_file(unit)?;
    if file == UnitFile::Foreign {
        return Err(foreign(unit));
    }
    let fragment = manager_fragment();
    let active = matches!(file, UnitFile::Ours(_))
        && fragment.as_ref().is_ok_and(|loaded| {
            loaded
                .as_deref()
                .is_some_and(|loaded| resolves_to(loaded, unit))
        });
    if matches!(file, UnitFile::Ours(_)) {
        // systemd can remove other links that share the unit's name. Only
        // remove the default-target link when it points to our fragment.
        if !active {
            match &fragment {
                Ok(Some(loaded)) => warnings.push(format!(
                    "The systemd user manager loads {UNIT} from {}. Removed the local cagents unit at {}",
                    loaded.display(),
                    unit.display()
                )),
                Err(error) => warnings.push(format!(
                    "{}. Removed the local cagents unit at {} and kept the background service's boot record",
                    error.message,
                    unit.display()
                )),
                Ok(None) => {}
            }
        }
        let wanted_by = Path::new("default.target.wants").join(UNIT);
        let mut reload = active;
        let (links, queried) = manager_boot_links(&wanted_by);
        if !queried && fragment.as_ref().is_ok_and(Option::is_some) {
            warnings.push("Could not inspect the systemd user manager for boot links outside the shell's config directory".to_owned());
        }
        for link in links {
            if link.is_absolute() && link.ends_with(&wanted_by) {
                reload |= remove_owned_link(&link, unit)?;
            }
        }
        let local_link = unit
            .parent()
            .expect("a unit path has a directory")
            .join(&wanted_by);
        remove_owned_link(&local_link, unit)?;
        std::fs::remove_file(unit).map_err(|error| {
            AppError::new(
                "daemon_boot",
                format!("Cannot remove {}: {error}", unit.display()),
            )
        })?;
        if reload && let Err(error) = systemctl(&["daemon-reload"]) {
            warnings.push(error.message);
        }
    }

    if active || matches!(fragment, Ok(None)) {
        // A daemon started later in this boot is no longer one the unit started.
        match cagents::instance::daemon_started_at_boot_directory() {
            Ok(directory) => {
                let record = cagents::instance::daemon_started_at_boot_record(&directory);
                match std::fs::remove_file(&record) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => warnings.push(format!("Cannot remove {}: {error}", record.display())),
                }
            }
            Err(error) => warnings.push(format!(
                "Cannot find the background service's runtime directory ({error}), so a background service an update starts later in this boot may still take its session variables from the user manager"
            )),
        }
    }
    let mut output = status_output(unit, &read_status(unit)?);
    if !warnings.is_empty() {
        output.data["warnings"] = json!(warnings);
        output.human = format!("{}\n{}", warnings.join("\n"), output.human);
    }
    Ok(output)
}

fn read_status(unit: &Path) -> Result<Status, AppError> {
    let file = unit_file(unit)?;
    let mut systemd_error = None;
    let loaded = manager_fragment().unwrap_or_else(|error| {
        systemd_error = Some(error.message);
        None
    });
    let installed = matches!(file, UnitFile::Ours(_))
        && loaded
            .as_deref()
            .is_some_and(|loaded| resolves_to(loaded, unit));
    let enabled = installed
        && match systemctl_output(&["show", "--property=Wants", "--value", "default.target"]) {
            Ok(wants) => wants
                .split(u8::is_ascii_whitespace)
                .any(|name| name == UNIT.as_bytes()),
            Err(error) => {
                systemd_error = Some(error.message);
                false
            }
        };
    let foreign = if installed {
        None
    } else {
        loaded.or_else(|| (file == UnitFile::Foreign).then(|| unit.to_owned()))
    };
    let program = match file {
        UnitFile::Ours(contents) if installed => program_of(&contents),
        _ => None,
    };
    Ok(Status {
        installed,
        enabled,
        systemd_error,
        foreign,
        program,
        linger: linger(),
        resume_sessions: settings_path()
            .map_err(|error| error.message)
            .and_then(|path| cagents::settings::resume_sessions_after_reboot(&path)),
    })
}

fn status_output(unit: &Path, status: &Status) -> CommandOutput {
    let starts_at_boot = status.enabled
        && status.linger == Some(true)
        && status.program.as_deref().is_some_and(Path::exists);
    CommandOutput {
        command: "daemon.boot",
        data: json!({
            "starts_at_boot": starts_at_boot,
            "unit": unit,
            "installed": status.installed,
            "foreign_unit": status.foreign.is_some(),
            "enabled": status.enabled,
            "systemd_error": status.systemd_error,
            "linger": status.linger,
            "program": status.program,
            "resume_sessions": status.resume_sessions.as_ref().ok(),
            "resume_sessions_error": status.resume_sessions.as_ref().err(),
        }),
        human: human(status),
    }
}

fn human(status: &Status) -> String {
    let mut lines = starting(status);
    lines.push(match &status.resume_sessions {
        Ok(true) => "Stopped chats and agents resume when this computer starts; agent apps in terminals, such as Claude Code, don't.".to_owned(),
        Ok(false) => "Stopped chats and agents stay stopped when this computer starts, except agents cut off in a task they were given, which go on by themselves; `cagents daemon boot enable --resume-sessions` resumes the others.".to_owned(),
        Err(error) => format!("Whether stopped chats and agents resume when this computer starts is unknown: {error}"),
    });
    lines.join("\n")
}

/// What decides whether the daemon starts at boot, line by line.
fn starting(status: &Status) -> Vec<String> {
    if let Some(foreign) = &status.foreign {
        return vec![format!(
            "A unit outside cagents' boot configuration is at {}. Check that unit for its startup settings.",
            foreign.display()
        )];
    }
    if let Some(error) = &status.systemd_error {
        return vec![format!(
            "Whether the background service starts at boot is unknown. {error}"
        )];
    }
    if !status.installed {
        return vec!["The background service starts at a graphical login, not at boot. `cagents daemon boot enable` starts it at boot."
            .to_owned()];
    }
    let mut lines = vec![match (status.enabled, status.linger) {
        (true, Some(true)) => "The background service starts at boot, before anyone logs in.".to_owned(),
        (true, Some(false)) => {
            "The background service's boot unit is enabled, but it starts only once you log in.".to_owned()
        }
        (true, None) => {
            "The background service's boot unit is enabled; whether it starts before anyone logs in is unknown, because loginctl did not say whether lingering is on."
                .to_owned()
        }
        (false, _) => format!(
            "The background service's boot unit is installed but not enabled; `systemctl --user enable {UNIT}` enables it."
        ),
    }];
    match status.linger {
        Some(true) => {}
        Some(false) => lines.push(
            "Your systemd user manager starts at boot only with lingering on: run `loginctl enable-linger` (your distribution may ask for an administrator)."
                .to_owned(),
        ),
        None => lines.push(
            "`loginctl show-user` reports whether lingering is on; `loginctl enable-linger` turns it on."
                .to_owned(),
        ),
    }
    if let Some(program) = &status.program
        && !program.exists()
    {
        lines.push(format!(
            "It runs {}, which no longer exists, so systemd skips it; `cagents daemon boot enable` points it at this installation.",
            program.display()
        ));
    }
    lines
}

/// How the unit starts the daemon: through an installation's `start` script
/// (which falls back to `previous` if `current` cannot run at all), or
/// directly through a package's `cagents` binary.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Launch {
    Starter(PathBuf),
    Direct(PathBuf),
}

impl Launch {
    fn executable(&self) -> &Path {
        match self {
            Self::Starter(path) | Self::Direct(path) => path,
        }
    }

    fn arguments(&self) -> &'static str {
        match self {
            Self::Starter(_) => "cagents daemon start",
            Self::Direct(_) => "daemon start",
        }
    }
}

/// Ensures `PREFIX/start` exists before enabling a unit that runs it.
fn ensure_starter(starter: &Path) -> Result<(), AppError> {
    let prefix = starter.parent().ok_or_else(|| {
        AppError::new(
            "daemon_boot",
            format!("Cannot find installation root for {}", starter.display()),
        )
    })?;
    let install = cagents::install::Install::at(prefix).map_err(|error| {
        AppError::new(
            "daemon_boot",
            format!("Cannot read installation at {}: {error}", prefix.display()),
        )
    })?;
    let lock = install.lock().map_err(|error| {
        AppError::new(
            "daemon_boot",
            format!("Cannot lock installation at {}: {error}", prefix.display()),
        )
    })?;
    install.write_starter(&lock).map_err(|error| {
        AppError::new(
            "daemon_boot",
            format!("Cannot write {}: {error}", starter.display()),
        )
    })
}

/// The unit that starts the daemon at boot.
///
/// `daemon start` returns once the daemon serves, leaving the daemon running
/// in its own session, so the unit is a oneshot that stays active. Stopping
/// or disabling the unit kills nothing: only its main process, which has
/// already exited, is in its kill set, and the daemon and its sessions stop
/// only with `cagents daemon stop` or the machine.
///
/// `daemon start` bounds its own wait, which an interrupted update's recovery
/// lengthens with each session it restores, so systemd adds no second limit.
/// A removed package or installation skips the unit rather than failing it.
fn render(launch: &Launch) -> Result<String, AppError> {
    let program = launch.executable();
    let Some(text) = program.to_str().filter(|text| !text.contains(['\n', '\r'])) else {
        return Err(AppError::new(
            "daemon_boot",
            format!(
                "A unit cannot run {}: its path is not UTF-8 or has a line break",
                program.display()
            ),
        ));
    };
    Ok(format!(
        "\
{HEADER}
[Unit]
Description=cagents daemon
Documentation=https://github.com/CarsonBurke/cagents/blob/main/docs/daemon.md
ConditionFileIsExecutable={condition}

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart={program} {arguments}
# The daemon then takes a graphical login's display and agent variables from
# the user manager for each terminal, rather than keeping these from boot.
Environment={at_boot}=1
KillMode=process
TimeoutStartSec=infinity

[Install]
WantedBy=default.target
",
        condition = text.replace('%', "%%"),
        program = systemd_executable(text),
        arguments = launch.arguments(),
        at_boot = cagents::instance::DAEMON_AT_BOOT_ENV,
    ))
}

/// `text`, a path, as the executable word in a systemd command line.
/// Specifiers expand in that word, while dollar signs stay literal.
fn systemd_executable(text: &str) -> String {
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
    {
        return text.to_owned();
    }
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

/// The program a unit this command wrote runs.
fn program_of(unit: &str) -> Option<PathBuf> {
    let line = unit
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))?;
    let program = line
        .strip_suffix(" cagents daemon start")
        .or_else(|| line.strip_suffix(" daemon start"))?;
    let program = program
        .strip_prefix('"')
        .and_then(|quoted| quoted.strip_suffix('"'))
        .map(|quoted| {
            quoted
                .replace("%%", "%")
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
        })
        .unwrap_or_else(|| program.to_owned());
    Some(PathBuf::from(program))
}

/// How the unit should start this `cagents`: an installation's `start` script
/// (which runs `current`, or `previous` if `current` cannot run at all), or a
/// package's stable `/usr/bin/cagents`, rather than a version's own file which
/// a later update removes.
fn stable_program() -> Result<Launch, AppError> {
    let current = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| {
            AppError::new("daemon_boot", format!("Cannot find this cagents: {error}"))
        })?;
    let candidates = std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|directory| directory.join("cagents"))
        .collect::<Vec<_>>();
    choose_program(
        &current,
        &candidates,
        |path| std::fs::canonicalize(path).ok(),
        |root| root.join(INSTALL_ROOT_MARKER).is_file(),
    )
    .ok_or_else(|| {
        AppError::new(
            "daemon_boot",
            format!(
                "Neither this installation's `current` link nor a `cagents` on your PATH runs this cagents ({}), so a unit could not survive an update. Run the installed `cagents daemon boot enable`",
                current.display()
            ),
        )
    })
}

/// The file install.sh keeps at the root of each installation, beside
/// `versions/` and the `current` link to the version it runs.
const INSTALL_ROOT_MARKER: &str = ".cagents-install-root";

/// The installation root holding `current` when it is
/// `ROOT/versions/VERSION/bin/cagents` and `ROOT` carries the marker.
fn installation_root(current: &Path, is_root: impl Fn(&Path) -> bool) -> Option<&Path> {
    let bin = current.parent()?;
    let version = bin.parent()?;
    let versions = version.parent()?;
    let root = versions.parent()?;
    (bin.file_name()? == "bin" && versions.file_name()? == "versions" && is_root(root))
        .then_some(root)
}

/// The stable launch for `current`, this executable's real path:
/// - within an installation whose `current/bin/cagents` resolves to `current`,
///   its `start` script so boot falls back to `previous` when `current` cannot
///   run at all;
/// - otherwise the first absolute `candidate` that is `current` by another
///   name, as a package's `/usr/bin/cagents` link is;
/// - otherwise `current` itself, unless it is inside an installation, whose
///   versions an update removes.
fn choose_program(
    current: &Path,
    candidates: &[PathBuf],
    resolve: impl Fn(&Path) -> Option<PathBuf>,
    is_root: impl Fn(&Path) -> bool,
) -> Option<Launch> {
    let root = installation_root(current, is_root);
    if let Some(root) = root
        && resolve(&root.join("current/bin/cagents")).as_deref() == Some(current)
    {
        return Some(Launch::Starter(root.join("start")));
    }
    candidates
        .iter()
        .filter(|candidate| candidate.is_absolute())
        .find(|candidate| resolve(candidate).as_deref() == Some(current))
        .cloned()
        .or_else(|| root.is_none().then(|| current.to_owned()))
        .map(Launch::Direct)
}

/// Where the user manager reads a user's own units.
fn unit_path() -> Result<PathBuf, AppError> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| AppError::new("daemon_boot", "Neither XDG_CONFIG_HOME nor HOME is set"))?;
    Ok(config.join("systemd/user").join(UNIT))
}

/// Whether this user's manager runs from boot, when `loginctl` says.
fn linger() -> Option<bool> {
    let output = Command::new("loginctl")
        .args(["show-user", &user_id(), "--property=Linger", "--value"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success());
    match output {
        Some(output) => parse_linger(&String::from_utf8_lossy(&output.stdout)),
        // logind knows no user without a session or lingering; its record of
        // who lingers is a file per user name.
        None => {
            let name = std::env::var("USER").ok().filter(|name| !name.is_empty())?;
            let directory = Path::new("/var/lib/systemd/linger");
            directory.is_dir().then(|| directory.join(name).exists())
        }
    }
}

fn parse_linger(value: &str) -> Option<bool> {
    match value.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

fn user_id() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }.to_string()
}

fn systemctl(arguments: &[&str]) -> Result<(), AppError> {
    systemctl_output(arguments).map(drop)
}

fn systemctl_output(arguments: &[&str]) -> Result<Vec<u8>, AppError> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| {
            AppError::new(
                "daemon_boot",
                format!(
                    "Cannot run systemctl: {error}; starting at boot needs a systemd user manager"
                ),
            )
        })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(AppError::new(
        "daemon_boot",
        format!(
            "`systemctl --user {}` failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_starts_the_daemon_once_and_never_stops_it() {
        let starter = Path::new("/home/someone/.local/share/cagents-install/start");
        let unit = render(&Launch::Starter(starter.to_owned())).unwrap();
        assert_eq!(unit.lines().next(), Some(HEADER));
        assert!(
            unit.contains(
                "ExecStart=/home/someone/.local/share/cagents-install/start cagents daemon start\n"
            ),
            "{unit}"
        );
        for line in [
            "ConditionFileIsExecutable=/home/someone/.local/share/cagents-install/start",
            "Type=oneshot",
            "RemainAfterExit=yes",
            "KillMode=process",
            // `daemon start` bounds its own wait, which recovery lengthens.
            "TimeoutStartSec=infinity",
            "WantedBy=default.target",
            "Environment=CAGENTS_DAEMON_AT_BOOT=1",
        ] {
            assert!(unit.lines().any(|l| l == line), "{line} in {unit}");
        }
        assert_eq!(program_of(&unit).as_deref(), Some(starter));
        assert!(matches!(classify(unit), UnitFile::Ours(_)));

        let direct = Path::new("/usr/bin/cagents");
        let direct_unit = render(&Launch::Direct(direct.to_owned())).unwrap();
        assert!(
            direct_unit.contains("ExecStart=/usr/bin/cagents daemon start\n"),
            "{direct_unit}"
        );
        assert!(
            direct_unit.contains("ConditionFileIsExecutable=/usr/bin/cagents\n"),
            "{direct_unit}"
        );
        assert_eq!(program_of(&direct_unit).as_deref(), Some(direct));
    }

    #[test]
    fn a_path_systemd_would_split_or_expand_is_quoted_and_read_back() {
        let program = Path::new("/home/some one/100%/$HOME/$$/cagents");
        let unit = render(&Launch::Direct(program.to_owned())).unwrap();
        assert!(
            unit.contains(r#"ExecStart="/home/some one/100%%/$HOME/$$/cagents" daemon start"#),
            "{unit}"
        );
        // Conditions expand specifiers but not variables, and take the rest
        // of the line as the path.
        assert!(
            unit.contains("ConditionFileIsExecutable=/home/some one/100%%/$HOME/$$/cagents\n"),
            "{unit}"
        );
        assert_eq!(program_of(&unit).as_deref(), Some(program));

        let starter = Path::new("/home/some one/100%/$HOME/$$/start");
        let starter_unit = render(&Launch::Starter(starter.to_owned())).unwrap();
        assert!(
            starter_unit.contains(
                r#"ExecStart="/home/some one/100%%/$HOME/$$/start" cagents daemon start"#
            ),
            "{starter_unit}"
        );
        assert_eq!(program_of(&starter_unit).as_deref(), Some(starter));

        assert!(render(&Launch::Direct(PathBuf::from("/home/u/a\nb/cagents"))).is_err());
        use std::os::unix::ffi::OsStrExt;
        assert!(
            render(&Launch::Direct(PathBuf::from(std::ffi::OsStr::from_bytes(
                b"/home/\xff/cagents"
            ))))
            .is_err()
        );
    }

    #[test]
    fn only_a_unit_this_command_wrote_is_replaced_or_removed() {
        assert!(matches!(
            classify(format!("{HEADER}\n[Unit]\n")),
            UnitFile::Ours(_)
        ));
        assert_eq!(
            classify("[Unit]\nDescription=my own\n".to_owned()),
            UnitFile::Foreign
        );
        // The header must be the first line, as the uninstallers check it.
        assert_eq!(classify(format!("# Mine.\n{HEADER}\n")), UnitFile::Foreign);
        let directory = tempfile::tempdir().unwrap();
        let unit = directory.path().join(UNIT);
        assert_eq!(unit_file(&unit).unwrap(), UnitFile::Absent);
        std::fs::write(directory.path().join("elsewhere"), format!("{HEADER}\n")).unwrap();
        std::os::unix::fs::symlink(directory.path().join("elsewhere"), &unit).unwrap();
        // A link, as `systemctl --user link` makes, is someone else's.
        assert_eq!(unit_file(&unit).unwrap(), UnitFile::Foreign);
        assert!(enable(&unit, Some(true)).is_err());
        assert!(disable(&unit).is_err());
        assert!(unit.is_symlink());
    }

    #[test]
    fn a_stale_unit_cannot_disable_or_supply_status_for_the_managers_unit() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        const ROOT: &str = "CAGENTS_BOOT_UNIT_TEST_ROOT";
        if let Some(path) = std::env::var_os(ROOT) {
            let path = PathBuf::from(path);
            let unit = path.join("shell").join(UNIT);
            let foreign = path.join("manager").join(UNIT);
            let wants = unit
                .parent()
                .unwrap()
                .join("default.target.wants")
                .join(UNIT);
            let runtime = cagents::instance::daemon_started_at_boot_directory().unwrap();
            std::fs::create_dir_all(&runtime).unwrap();
            let marker = cagents::instance::daemon_started_at_boot_record(&runtime);
            std::fs::write(&marker, "").unwrap();

            let status = read_status(&unit).unwrap();
            let output = disable(&unit).unwrap();
            let calls = std::fs::read_to_string(path.join("systemctl-calls")).unwrap();
            assert!(
                calls.lines().all(|line| line.starts_with("--user show ")),
                "{calls}"
            );
            assert_eq!(status.foreign.as_deref(), Some(foreign.as_path()));
            assert!(!status.installed && !status.enabled);
            assert_eq!(status.program, None);
            assert_eq!(output.data["starts_at_boot"], json!(false));
            assert!(!unit.exists());
            assert!(marker.is_file());
            assert_eq!(std::fs::read_link(&wants).unwrap(), foreign);
            assert_eq!(std::fs::read_to_string(&foreign).unwrap(), "# Foreign\n");

            // Even when the manager loads our fragment, a foreign link
            // sharing its name is neither our enablement nor ours to remove.
            std::fs::write(&unit, format!("{HEADER}\nExecStart=/bin/sh daemon start\n")).unwrap();
            std::fs::remove_file(path.join("fragment")).unwrap();
            let unverified = read_status(&unit).unwrap();
            assert!(unverified.systemd_error.is_some());
            assert!(human(&unverified).contains("unknown"));

            std::fs::write(path.join("fragment"), unit.as_os_str().as_encoded_bytes()).unwrap();
            let status = read_status(&unit).unwrap();
            assert!(status.installed && !status.enabled);
            assert_eq!(status.foreign, None);
            std::fs::write(path.join("wants"), format!("other.service {UNIT}\n")).unwrap();
            assert!(read_status(&unit).unwrap().enabled);
            disable(&unit).unwrap();
            let calls = std::fs::read_to_string(path.join("systemctl-calls")).unwrap();
            assert_eq!(
                calls
                    .lines()
                    .filter(|line| !line.starts_with("--user show "))
                    .collect::<Vec<_>>(),
                ["--user daemon-reload"]
            );
            assert!(!unit.exists());
            assert!(!marker.exists());
            assert_eq!(std::fs::read_link(&wants).unwrap(), foreign);

            // The fragment is found through an extra search directory.
            // Test both the reported enablement and the search path fallback
            // for systemd versions that only report system enablement links.
            let searched_root = path.join("manager config 'with quotes'/systemd/user");
            let hidden_root = path.join("unsearched manager config\n/systemd/user");
            let dependency = Path::new("default.target.wants").join(UNIT);
            let searched_link = searched_root.join(&dependency);
            let reported_link = hidden_root.join(&dependency);
            let unrelated_link = hidden_root.join("another.target.wants").join(UNIT);
            let foreign_link = path.join("manager").join(&dependency);
            std::fs::write(&unit, format!("{HEADER}\n")).unwrap();
            std::fs::write(path.join("fragment"), unit.as_os_str().as_encoded_bytes()).unwrap();
            for link in [
                &searched_link,
                &reported_link,
                &unrelated_link,
                &foreign_link,
            ] {
                std::fs::create_dir_all(link.parent().unwrap()).unwrap();
                symlink(
                    if link == &foreign_link {
                        &foreign
                    } else {
                        &unit
                    },
                    link,
                )
                .unwrap();
            }
            for (fixture, data) in [
                ("links", json!([[reported_link, unrelated_link]])),
                (
                    "paths",
                    json!([unit.parent().unwrap(), searched_root, path.join("manager")]),
                ),
            ] {
                std::fs::write(
                    path.join(fixture),
                    json!({"type": "as", "data": data}).to_string(),
                )
                .unwrap();
            }
            disable(&unit).unwrap();
            assert!(!unit.exists());
            assert!(!searched_link.is_symlink());
            assert!(!reported_link.is_symlink());
            assert_eq!(std::fs::read_link(foreign_link).unwrap(), foreign);
            assert_eq!(std::fs::read_link(unrelated_link).unwrap(), unit);

            // With the default search paths replaced, older systemd reports
            // neither the persistent config root nor its enablement link.
            std::fs::write(&unit, format!("{HEADER}\n")).unwrap();
            symlink(&unit, &reported_link).unwrap();
            for (fixture, data) in [
                ("links", json!([[]])),
                ("paths", json!([unit.parent().unwrap()])),
                (
                    "environment",
                    json!([
                        "HOME=/somewhere/else",
                        format!(
                            "XDG_CONFIG_HOME={}",
                            hidden_root.parent().unwrap().parent().unwrap().display()
                        )
                    ]),
                ),
            ] {
                std::fs::write(
                    path.join(fixture),
                    json!({"type": "as", "data": data}).to_string(),
                )
                .unwrap();
            }
            std::fs::write(path.join("runtime-bus-unavailable"), "").unwrap();
            disable(&unit).unwrap();
            assert!(!reported_link.is_symlink());
            assert!(!unit.exists());
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        for child in [
            "bin",
            "home",
            "manager",
            "run",
            "shell/default.target.wants",
        ] {
            std::fs::create_dir_all(path.join(child)).unwrap();
        }
        let unit = path.join("shell").join(UNIT);
        let foreign = path.join("manager").join(UNIT);
        let wants = unit
            .parent()
            .unwrap()
            .join("default.target.wants")
            .join(UNIT);
        std::fs::write(&unit, format!("{HEADER}\nExecStart=/bin/sh daemon start\n")).unwrap();
        std::fs::write(&foreign, "# Foreign\n").unwrap();
        symlink(&foreign, &wants).unwrap();
        std::fs::write(
            path.join("fragment"),
            foreign.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        let systemctl = path.join("bin/systemctl");
        std::fs::write(
            &systemctl,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$CAGENTS_BOOT_UNIT_TEST_ROOT/systemctl-calls"
case "$2" in
    show)
        case "$3" in
            --property=FragmentPath) /bin/cat "$CAGENTS_BOOT_UNIT_TEST_ROOT/fragment" ;;
            --property=Wants) [ ! -f "$CAGENTS_BOOT_UNIT_TEST_ROOT/wants" ] || /bin/cat "$CAGENTS_BOOT_UNIT_TEST_ROOT/wants" ;;
            *) exit 2 ;;
        esac ;;

    is-enabled | disable | daemon-reload) exit 0 ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();
        let busctl = path.join("bin/busctl");
        std::fs::write(
            &busctl,
            r#"#!/bin/sh
if [ -f "$CAGENTS_BOOT_UNIT_TEST_ROOT/runtime-bus-unavailable" ]; then
    [ "${DBUS_SESSION_BUS_ADDRESS-}" = unix:path=/fixture/session-bus ] || exit 1
else
    [ -z "${DBUS_SESSION_BUS_ADDRESS+x}" ] || exit 1
fi
case "$4 $8" in
    'call GetUnitFileLinks') exec /bin/cat "$CAGENTS_BOOT_UNIT_TEST_ROOT/links" ;;
    'get-property UnitPath') exec /bin/cat "$CAGENTS_BOOT_UNIT_TEST_ROOT/paths" ;;
    'get-property Environment') exec /bin/cat "$CAGENTS_BOOT_UNIT_TEST_ROOT/environment" ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(busctl, std::fs::Permissions::from_mode(0o700)).unwrap();
        let loginctl = path.join("bin/loginctl");
        std::fs::write(&loginctl, "#!/bin/sh\nprintf 'yes\\n'\n").unwrap();
        std::fs::set_permissions(loginctl, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _bus = std::os::unix::net::UnixListener::bind(path.join("run/bus")).unwrap();
        let receipt = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "control::boot::tests::a_stale_unit_cannot_disable_or_supply_status_for_the_managers_unit", "--nocapture"])
            .env_clear()
            .env(ROOT, path)
            .env("HOME", path.join("home"))
            .env("XDG_RUNTIME_DIR", path.join("run"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/fixture/session-bus")
            .env("PATH", path.join("bin"))
            .output().unwrap();
        assert!(
            receipt.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&receipt.stdout),
            String::from_utf8_lossy(&receipt.stderr)
        );
    }

    #[test]
    fn an_installation_runs_its_starter_script_whatever_its_prefix() {
        let current = Path::new("/opt/tools/cagents/versions/0.2.4/bin/cagents");
        let starter = PathBuf::from("/opt/tools/cagents/start");
        let link = PathBuf::from("/home/u/.local/bin/cagents");
        let is_root = |root: &Path| root == Path::new("/opt/tools/cagents");
        let resolve = |path: &Path| match path.to_str() {
            Some("/opt/tools/cagents/current/bin/cagents" | "/home/u/.local/bin/cagents") => {
                Some(current.to_owned())
            }
            Some("/usr/bin/cagents") => Some(PathBuf::from("/usr/lib/cagents/bin/cagents")),
            _ => None,
        };
        assert_eq!(
            choose_program(current, &[link.clone()], resolve, is_root),
            Some(Launch::Starter(starter))
        );
        // Not the version `current` points at: only another name will do,
        // never this version's own file, which a later update removes.
        let older = Path::new("/opt/tools/cagents/versions/0.2.3/bin/cagents");
        let resolve_older = |path: &Path| (path == link).then(|| older.to_owned());
        assert_eq!(
            choose_program(older, &[link.clone()], resolve_older, is_root),
            Some(Launch::Direct(link))
        );
        assert_eq!(
            choose_program(
                older,
                &[PathBuf::from("/usr/bin/cagents")],
                resolve,
                is_root
            ),
            None
        );
        // Without the marker, a `versions` directory is not an installation.
        let built = Path::new("/src/versions/x/bin/cagents");
        assert_eq!(
            choose_program(built, &[], |_| None, |_| false),
            Some(Launch::Direct(built.to_owned()))
        );
    }

    #[test]
    fn enabling_writes_the_starter_script_if_absent() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let prefix = directory.path().join("install");
        let versions = prefix.join("versions");
        std::fs::create_dir_all(&versions).unwrap();
        for private in [&prefix, &versions] {
            std::fs::set_permissions(private, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(prefix.join(INSTALL_ROOT_MARKER), "cagents install root\n").unwrap();
        let starter = prefix.join("start");
        assert!(!starter.exists());
        ensure_starter(&starter).unwrap();
        let mode = std::fs::metadata(&starter).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn a_package_runs_the_name_on_path() {
        let packaged = Path::new("/usr/lib/cagents/bin/cagents");
        let resolve =
            |path: &Path| (path == Path::new("/usr/bin/cagents")).then(|| packaged.to_owned());
        assert_eq!(
            choose_program(
                packaged,
                &[
                    PathBuf::from("relative/cagents"),
                    PathBuf::from("/usr/bin/cagents")
                ],
                resolve,
                |_| false
            ),
            Some(Launch::Direct(PathBuf::from("/usr/bin/cagents")))
        );
        let direct = Path::new("/usr/bin/cagents");
        assert_eq!(
            choose_program(direct, &[], |_| None, |_| false),
            Some(Launch::Direct(direct.to_owned()))
        );
    }

    #[test]
    fn status_says_what_keeps_the_daemon_from_starting_at_boot() {
        let unit = Path::new("/home/u/.config/systemd/user").join(UNIT);
        let absent = Status {
            installed: false,
            foreign: None,
            enabled: false,
            systemd_error: None,
            linger: Some(true),
            program: None,
            resume_sessions: Ok(false),
        };
        assert!(human(&absent).contains("`cagents daemon boot enable`"));
        let foreign = Status {
            foreign: Some(unit.clone()),
            ..absent.clone()
        };
        assert!(human(&foreign).contains(unit.to_string_lossy().as_ref()));
        let lingerless = Status {
            installed: true,
            foreign: None,
            enabled: true,
            systemd_error: None,
            linger: Some(false),
            program: None,
            resume_sessions: Ok(true),
        };
        let text = human(&lingerless);
        assert!(text.contains("starts only once you log in"), "{text}");
        assert!(text.contains("loginctl enable-linger"), "{text}");
        let unknown = Status {
            linger: None,
            ..lingerless.clone()
        };
        let text = human(&unknown);
        assert!(text.contains("unknown"), "{text}");
        assert!(!text.contains("only once you log in"), "{text}");
        let ready = Status {
            linger: Some(true),
            ..lingerless
        };
        assert_eq!(
            human(&ready),
            "The background service starts at boot, before anyone logs in.\nStopped chats and agents resume when this computer starts; agent apps in terminals, such as Claude Code, don't."
        );
    }

    #[test]
    fn status_says_whether_sessions_resume_and_how_to_turn_it_on() {
        let unit = Path::new("/home/u/.config/systemd/user").join(UNIT);
        let off = Status {
            installed: true,
            foreign: None,
            enabled: true,
            systemd_error: None,
            linger: Some(true),
            program: None,
            resume_sessions: Ok(false),
        };
        let text = human(&off);
        assert!(text.contains("stay stopped"), "{text}");
        assert!(text.contains("go on by themselves"), "{text}");
        assert!(
            text.contains("`cagents daemon boot enable --resume-sessions`"),
            "{text}"
        );
        assert_eq!(
            status_output(&unit, &off).data["resume_sessions"],
            json!(false)
        );
        // Said even when the daemon does not start at boot: a daemon a
        // window or a command starts still resumes them.
        let foreign = Status {
            foreign: Some(unit.clone()),
            installed: false,
            resume_sessions: Ok(true),
            ..off.clone()
        };
        assert!(human(&foreign).contains("resume when this computer starts;"));
        assert_eq!(
            status_output(&unit, &foreign).data["resume_sessions"],
            json!(true)
        );
        let unreadable = Status {
            resume_sessions: Err("cannot read settings.toml: bad".into()),
            ..off
        };
        let text = human(&unreadable);
        assert!(
            text.contains("unknown: cannot read settings.toml: bad"),
            "{text}"
        );
        assert!(status_output(&unit, &unreadable).data["resume_sessions"].is_null());
    }

    #[test]
    fn enable_changes_whether_sessions_resume_only_when_told() {
        let parse = |arguments: &[&str]| {
            let mut words = vec!["cagents", "daemon", "boot", "enable"];
            words.extend_from_slice(arguments);
            match Cli::try_parse_from(words).map(|cli| cli.command) {
                Ok(TopCommand::Daemon {
                    command:
                        DaemonCommand::Boot {
                            command:
                                BootCommand::Enable {
                                    resume_sessions,
                                    no_resume_sessions,
                                },
                        },
                }) => Ok((resume_sessions, no_resume_sessions)),
                Ok(other) => panic!("{other:?}"),
                Err(error) => Err(error.kind()),
            }
        };
        assert_eq!(parse(&[]), Ok((false, false)));
        assert_eq!(parse(&["--resume-sessions"]), Ok((true, false)));
        assert_eq!(parse(&["--no-resume-sessions"]), Ok((false, true)));
        assert_eq!(
            parse(&["--resume-sessions", "--no-resume-sessions"]),
            Err(clap::error::ErrorKind::ArgumentConflict)
        );
    }

    #[test]
    fn linger_is_unknown_unless_loginctl_says() {
        assert_eq!(parse_linger("yes\n"), Some(true));
        assert_eq!(parse_linger("no"), Some(false));
        assert_eq!(parse_linger(""), None);
        assert_eq!(parse_linger("maybe"), None);
    }
}
