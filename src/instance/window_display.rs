//! The desktop connection of an authenticated Linux window lease owner.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
};

const ENV_LIMIT: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct WindowDisplay {
    display: Option<OsString>,
    wayland: Option<OsString>,
    authority: Option<OsString>,
    session_type: Option<OsString>,
    session_bus: Option<OsString>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WindowDisplays {
    pub(crate) boot: crate::model::BootId,
    pub(crate) slots: BTreeMap<String, WindowDisplay>,
}

impl WindowDisplay {
    pub(crate) fn read(process: &Path) -> io::Result<Self> {
        let mut environment = Vec::new();
        File::open(process.join("environ"))?
            .take(ENV_LIMIT + 1)
            .read_to_end(&mut environment)?;
        if environment.len() as u64 > ENV_LIMIT {
            return Err(io::Error::other(
                "The window's environment exceeds the read limit",
            ));
        }
        from_environment(&environment, || fs::read_link(process.join("cwd")))
    }

    pub(crate) fn for_probe(&self, command: &mut Command) {
        apply(command, "DISPLAY", self.display.as_deref());
        apply(command, "WAYLAND_DISPLAY", self.wayland.as_deref());
        apply(command, "XAUTHORITY", self.authority.as_deref());
        apply(command, "XDG_SESSION_TYPE", self.session_type.as_deref());
    }

    pub(super) fn for_relaunch(&self, command: &mut Command) {
        self.for_probe(command);
        // Never let a descriptor from the updater override the checked display.
        command.env_remove("WAYLAND_SOCKET");
        apply(
            command,
            "DBUS_SESSION_BUS_ADDRESS",
            self.session_bus.as_deref(),
        );
    }
}

fn apply(command: &mut Command, key: &str, value: Option<&OsStr>) {
    match value {
        Some(value) => command.env(key, value),
        None => command.env_remove(key),
    };
}

fn from_environment(
    environment: &[u8],
    cwd: impl Fn() -> io::Result<PathBuf>,
) -> io::Result<WindowDisplay> {
    let find = |key: &str| {
        environment.split(|byte| *byte == 0).find_map(|entry| {
            let value = entry.strip_prefix(key.as_bytes())?.strip_prefix(b"=")?;
            (!value.is_empty()).then_some(OsStr::from_bytes(value))
        })
    };
    if find("WAYLAND_SOCKET").is_some() {
        return Err(io::Error::other(
            "The window's inherited Wayland connection cannot be reopened",
        ));
    }
    let display = find("DISPLAY").map(OsStr::to_owned);
    let wayland = find("WAYLAND_DISPLAY")
        .map(|display| {
            let path = Path::new(display);
            if path.is_absolute() {
                return Ok(path.to_owned());
            }
            // The checked probe has its own private runtime directory.
            let runtime = find("XDG_RUNTIME_DIR")
                .map(Path::new)
                .filter(|path| path.is_absolute())
                .ok_or_else(|| {
                    io::Error::other("The window's Wayland runtime directory is unavailable")
                })?;
            Ok::<_, io::Error>(runtime.join(path))
        })
        .transpose()?;
    if display.is_none() && wayland.is_none() {
        return Err(io::Error::other(
            "The window has no named Wayland or X11 display",
        ));
    }
    let authority = find("XAUTHORITY")
        .map(PathBuf::from)
        .or_else(|| find("HOME").map(|home| Path::new(home).join(".Xauthority")))
        .map(|path| {
            if path.is_absolute() {
                Ok(path)
            } else {
                Ok::<_, io::Error>(cwd()?.join(path))
            }
        })
        .transpose()?;
    Ok(WindowDisplay {
        display,
        wayland: wayland.map(PathBuf::into_os_string),
        authority: authority.map(PathBuf::into_os_string),
        session_type: find("XDG_SESSION_TYPE").map(OsStr::to_owned),
        session_bus: find("DBUS_SESSION_BUS_ADDRESS").map(OsStr::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_and_relaunch_take_only_the_original_desktop_environment() {
        let display = from_environment(
            b"DISPLAY=:99\0WAYLAND_DISPLAY=wayland-fixture\0XDG_RUNTIME_DIR=/fixture/runtime\0XAUTHORITY=desktop-cookie\0XDG_SESSION_TYPE=x11\0DBUS_SESSION_BUS_ADDRESS=unix:path=/fixture/bus\0TOKEN=fixture-secret\0",
            || Ok(PathBuf::from("/fixture/source")),
        )
        .unwrap();
        let mut probe = Command::new("fixture-ui");
        display.for_probe(&mut probe);
        let expected = BTreeMap::from([
            (OsStr::new("DISPLAY"), Some(OsStr::new(":99"))),
            (
                OsStr::new("WAYLAND_DISPLAY"),
                Some(OsStr::new("/fixture/runtime/wayland-fixture")),
            ),
            (
                OsStr::new("XAUTHORITY"),
                Some(OsStr::new("/fixture/source/desktop-cookie")),
            ),
            (OsStr::new("XDG_SESSION_TYPE"), Some(OsStr::new("x11"))),
        ]);
        assert_eq!(probe.get_envs().collect::<BTreeMap<_, _>>(), expected);
        let mut reopened = Command::new("fixture-ui");
        display.for_relaunch(&mut reopened);
        let mut expected = expected;
        expected.insert(OsStr::new("WAYLAND_SOCKET"), None);
        expected.insert(
            OsStr::new("DBUS_SESSION_BUS_ADDRESS"),
            Some(OsStr::new("unix:path=/fixture/bus")),
        );
        assert_eq!(reopened.get_envs().collect::<BTreeMap<_, _>>(), expected);
    }

    #[test]
    fn a_headless_or_descriptor_only_source_cannot_be_probed() {
        for environment in [
            b"DISPLAY=\0WAYLAND_DISPLAY=\0".as_slice(),
            b"WAYLAND_SOCKET=3\0",
            b"WAYLAND_SOCKET=3\0DISPLAY=:99\0",
            b"WAYLAND_SOCKET=3\0WAYLAND_DISPLAY=/fixture/named\0",
        ] {
            assert!(from_environment(environment, || unreachable!()).is_err());
        }
    }
}
