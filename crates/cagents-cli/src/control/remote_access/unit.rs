//! The systemd user unit that keeps `cagents-link serve` running.
use super::*;

pub(super) const NAME: &str = "dev.cagents.Cagents.RemoteAccess.service";

/// The unit's first line, by which it is known for one written here.
const HEADER: &str =
    "# Installed by `cagents remote-access on`; `cagents remote-access off` removes it.";

fn path() -> Result<PathBuf, AppError> {
    Ok(boot::units().map_err(ours)?.join(NAME))
}

fn ours(error: AppError) -> AppError {
    failed(error.message)
}

fn systemctl(arguments: &[&str]) -> Result<(), AppError> {
    boot::systemctl(arguments).map_err(ours)
}

/// The `cagents-link` the unit runs, by a name that updates keep.
pub(super) fn program() -> Result<PathBuf, AppError> {
    let beside = link_program()?;
    let stable = boot::stable_program().map_err(|_| {
        failed(
            "A unit could not find this cagents again after an update. Run the installed `cagents remote-access on`",
        )
    })?;
    let stable = stable.with_file_name(cagents::companion::Product::Link.file_name());
    Ok(if stable.is_file() { stable } else { beside })
}

pub(super) fn render(
    program: &Path,
    access: &Path,
    socket: &Path,
    settings: &Path,
) -> Result<String, AppError> {
    let text = |path: &Path| {
        path.to_str()
            .filter(|text| !text.contains(['\n', '\r']))
            .map(boot::systemd_executable)
            .ok_or_else(|| {
                failed(format!(
                    "A unit cannot name {}: it is not UTF-8 or has a line break",
                    path.display()
                ))
            })
    };
    // Variables expand in every word but the first.
    let argument = |path: &Path| text(path).map(|text| text.replace('$', "$$"));
    Ok(format!(
        "\
{HEADER}
[Unit]
Description=cagents remote access for paired computers
Documentation=https://github.com/CarsonBurke/cagents/blob/main/docs/computer-links.md
StartLimitIntervalSec=0

[Service]
ExecStart={program} serve --access {access} --socket {socket} --settings {settings}
Restart=on-failure
RestartSec=10
# It speaks to the network before it knows to whom, and needs little.
NoNewPrivileges=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
UMask=0077
LimitCORE=0

[Install]
WantedBy=default.target
",
        program = text(program)?,
        access = argument(access)?,
        socket = argument(socket)?,
        settings = argument(settings)?,
    ))
}

/// Whether a unit written here is at `unit`. Another by its name is an error.
fn is_installed(unit: &Path) -> Result<bool, AppError> {
    match std::fs::symlink_metadata(unit) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failed(format!("Cannot read {}: {error}", unit.display()))),
        Ok(metadata) if metadata.is_file() => {
            let contents = std::fs::read_to_string(unit)
                .map_err(|error| failed(format!("Cannot read {}: {error}", unit.display())))?;
            if contents.lines().next() == Some(HEADER) {
                return Ok(true);
            }
        }
        Ok(_) => {}
    }
    Err(failed(format!(
        "{} was not written by `cagents remote-access on`, so it is left as it is. Move it aside, then try again",
        unit.display()
    )))
}

/// Writes the unit and has it run now and whenever this user's systemd does.
pub(super) fn install(contents: &str) -> Result<(), AppError> {
    let unit = path()?;
    is_installed(&unit)?;
    let directory = unit.parent().expect("a unit path has a directory");
    std::fs::create_dir_all(directory)
        .and_then(|()| {
            // Written whole, then renamed, so systemd never reads half a unit.
            let mut file = tempfile::NamedTempFile::new_in(directory)?;
            file.write_all(contents.as_bytes())?;
            file.persist(&unit).map_err(|error| error.error)?;
            Ok(())
        })
        .map_err(|error| failed(format!("Cannot write {}: {error}", unit.display())))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", NAME])?;
    // It reads its ports and relays only as it starts.
    systemctl(&["restart", NAME])
}

/// Stops the unit and removes it, if it is there.
pub(super) fn remove() -> Result<(), AppError> {
    let unit = path()?;
    if !is_installed(&unit)? {
        return Ok(());
    }
    systemctl(&["disable", "--now", NAME])?;
    std::fs::remove_file(&unit)
        .map_err(|error| failed(format!("Cannot remove {}: {error}", unit.display())))?;
    systemctl(&["daemon-reload"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_runs_one_program_with_each_path_as_one_word() {
        let unit = render(
            Path::new("/opt/my apps/cagents-link"),
            Path::new("/home/a/50% $HOME/remote-access"),
            Path::new("/run/user/1000/cagents/links/serve.sock"),
            Path::new("/home/a/.config/cagents/settings.toml"),
        )
        .unwrap();
        assert_eq!(unit.lines().next(), Some(HEADER));
        assert!(
            unit.contains(
                "ExecStart=\"/opt/my apps/cagents-link\" serve --access \"/home/a/50%% $$HOME/remote-access\" --socket /run/user/1000/cagents/links/serve.sock --settings /home/a/.config/cagents/settings.toml\n"
            ),
            "{unit}"
        );
        for path in ["/a\nExecStart=/bin/sh", "/a\rb"] {
            let good = Path::new("/a");
            assert!(render(good, Path::new(path), good, good).is_err());
        }
    }

    #[test]
    fn someone_elses_unit_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let unit = directory.path().join(NAME);
        assert!(!is_installed(&unit).unwrap());
        std::fs::write(&unit, format!("{HEADER}\n[Unit]\n")).unwrap();
        assert!(is_installed(&unit).unwrap());
        std::fs::write(&unit, "[Unit]\n").unwrap();
        assert!(is_installed(&unit).is_err());
        std::fs::remove_file(&unit).unwrap();
        std::os::unix::fs::symlink("/dev/null", &unit).unwrap();
        assert!(is_installed(&unit).is_err());
    }
}
