//! Hold a registered child in a trusted image until the daemon confirms
//! its scope. Exec keeps the same PID, process group, cwd and provider pipes.
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    daemon::{adopted_orphans::Registration, process_scope::confirm_session_scope},
    descriptor_frame::{FrameByteOrder, receive_json_with_fds_until, send_json_with_fds_until},
};

const ARGUMENT: &str = "--internal-scoped-provider-exec";
const TIMEOUT: Duration = Duration::from_secs(30);
// Covers the Linux exec argument/environment limit even with JSON byte
// arrays for non-UTF-8 OS strings.
const MAX_FRAME: usize = 32 << 20;
const MAX_STATUS: u64 = 1024;

#[derive(Serialize, Deserialize)]
struct Launch {
    scope: String,
    program: OsString,
    arguments: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
}

pub(super) struct ExecGate(UnixStream);

impl ExecGate {
    pub(super) fn spawn(
        configure: impl FnOnce(&mut Command),
    ) -> io::Result<(Child, Registration, Self)> {
        let (control, remote) = UnixStream::pair()?;
        let fd = remote.as_raw_fd();
        let image = crate::process::own_image()?;
        let mut command = Command::new(image.path());
        // The provider's environment, including dynamic loader settings,
        // may only take effect after enrollment.
        command.env_clear().arg(ARGUMENT).arg(fd.to_string());
        configure(&mut command);
        // SAFETY: these hooks only call async-signal-safe syscalls.
        unsafe {
            command.pre_exec(move || {
                crate::daemon::seal_inherited_descriptors()?;
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let (child, registration) = crate::daemon::adopted_orphans::spawn_owned(&mut command)?;
        Ok((child, registration, Self(control)))
    }

    /// Release only after the exact scope is known. Keep the parent-side
    /// account lease until the child's close-on-exec status channel settles.
    pub(super) fn release(self, command: &Command, scope: String) -> Result<(), String> {
        let launch = Launch {
            scope,
            program: command.get_program().to_owned(),
            arguments: command.get_args().map(ToOwned::to_owned).collect(),
            environment: command
                .get_envs()
                .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
                .collect(),
        };
        send_json_with_fds_until(
            &self.0,
            &launch,
            &[],
            Instant::now() + TIMEOUT,
            MAX_FRAME,
            0,
            FrameByteOrder::LittleEndian,
        )?;
        self.0
            .set_read_timeout(Some(TIMEOUT))
            .map_err(|error| error.to_string())?;
        let mut status = Vec::new();
        self.0
            .take(MAX_STATUS)
            .read_to_end(&mut status)
            .map_err(|error| error.to_string())?;
        match status.as_slice() {
            [b'R'] => Ok(()),
            [b'E', message @ ..] | [b'R', b'E', message @ ..] => {
                Err(String::from_utf8_lossy(message).into_owned())
            }
            _ => Err("Scoped provider stage exited before exec".into()),
        }
    }
}

#[used]
#[unsafe(link_section = ".init_array")]
static EXEC_PROVIDER: extern "C" fn() = exec_if_requested;

extern "C" fn exec_if_requested() {
    let Some(arguments) = crate::process::command_line() else {
        return;
    };
    if arguments.get(1).map(Vec::as_slice) != Some(ARGUMENT.as_bytes()) {
        return;
    }
    let fd = arguments
        .get(2)
        .filter(|_| arguments.len() == 3)
        .and_then(|fd| std::str::from_utf8(fd).ok()?.parse::<RawFd>().ok())
        .filter(|fd| *fd > 2);
    let Some(fd) = fd else {
        std::process::exit(126);
    };
    if crate::descriptor::validate_connected_unix_stream(fd).is_err() {
        std::process::exit(126);
    }
    // SAFETY: the inherited connected UnixStream fd was just validated.
    let mut control = unsafe { UnixStream::from_raw_fd(fd) };
    let Err(error) = exec_provider(&mut control);
    let _ = control.write_all(b"E");
    let _ = control.write_all(error.as_bytes());
    std::process::exit(126);
}

fn exec_provider(control: &mut UnixStream) -> Result<std::convert::Infallible, String> {
    // SAFETY: the control socket owns a live fd.
    if unsafe { libc::fcntl(control.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error().to_string());
    }
    let (launch, _) = receive_json_with_fds_until::<Launch>(
        control,
        Instant::now() + TIMEOUT,
        MAX_FRAME,
        0,
        FrameByteOrder::LittleEndian,
    )?;
    let mut command = Command::new(launch.program);
    command
        .args(launch.arguments)
        .env_clear()
        .envs(launch.environment);
    confirm_session_scope(std::process::id(), &launch.scope).map_err(|error| error.to_string())?;
    control.write_all(b"R").map_err(|error| error.to_string())?;
    // Success closes the gate in the kernel. A failed exec leaves it
    // open so the parent gets the original startup error.
    Err(command.exec().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invalid_control_descriptor_is_refused() {
        let image = crate::process::own_image().unwrap();
        let status = Command::new(image.path())
            .arg(ARGUMENT)
            .arg(RawFd::MAX.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(126));
    }

    #[test]
    fn an_unconfirmed_stage_cannot_execute_the_payload() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("exec");
        let mut payload = Command::new("/bin/sh");
        payload
            .args(["-c", "printf ran > \"$1\"", "payload"])
            .arg(&marker);

        // Missing enrollment closes the gate without sending a launch.
        let (mut child, _registration, gate) = ExecGate::spawn(|_| {}).unwrap();
        drop(gate);
        assert_eq!(child.wait().unwrap().code(), Some(126));
        assert!(!marker.exists());

        // An accepted release frame must still match the child's own cgroup.
        let (mut child, _registration, gate) = ExecGate::spawn(|_| {}).unwrap();
        let error = gate
            .release(&payload, "/cagents-session-unconfirmed.scope".into())
            .unwrap_err();
        assert!(error.contains("membership"), "{error}");
        assert_eq!(child.wait().unwrap().code(), Some(126));
        assert!(!marker.exists());
    }
}
