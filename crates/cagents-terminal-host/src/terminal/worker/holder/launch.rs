//! Keep the PTY root behind a control socket until its holder publishes.
use super::*;
use base64::Engine as _;
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString, OsStr, OsString},
    io::Write,
    os::unix::ffi::OsStrExt,
};

pub(super) const ARGUMENT: &str = "--cagents-terminal-root";

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::terminal::worker) struct CommandBuilder {
    argv: Vec<OsString>,
    env: BTreeMap<OsString, OsString>,
    cwd: Option<OsString>,
}

impl CommandBuilder {
    pub(in crate::terminal::worker) fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            argv: vec![program.as_ref().to_owned()],
            env: std::env::vars_os().collect(),
            cwd: None,
        }
    }

    pub(in crate::terminal::worker) fn args(
        &mut self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) {
        self.argv
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
    }

    pub(in crate::terminal::worker) fn get_argv(&self) -> &[OsString] {
        &self.argv
    }

    pub(in crate::terminal::worker) fn get_argv_mut(&mut self) -> &mut Vec<OsString> {
        &mut self.argv
    }

    pub(in crate::terminal::worker) fn env(
        &mut self,
        key: impl AsRef<OsStr>,
        value: impl AsRef<OsStr>,
    ) {
        self.env
            .insert(key.as_ref().to_owned(), value.as_ref().to_owned());
    }

    pub(in crate::terminal::worker) fn env_remove(&mut self, key: impl AsRef<OsStr>) {
        self.env.remove(key.as_ref());
    }

    pub(in crate::terminal::worker) fn env_clear(&mut self) {
        self.env.clear();
    }

    pub(in crate::terminal::worker) fn get_env(&self, key: impl AsRef<OsStr>) -> Option<&OsStr> {
        self.env.get(key.as_ref()).map(OsString::as_os_str)
    }

    pub(in crate::terminal::worker) fn iter_full_env_as_str(
        &self,
    ) -> impl Iterator<Item = (&str, &str)> {
        self.env
            .iter()
            .filter_map(|(key, value)| Some((key.to_str()?, value.to_str()?)))
    }

    pub(in crate::terminal::worker) fn cwd(&mut self, path: impl AsRef<OsStr>) {
        self.cwd = Some(path.as_ref().to_owned());
    }

    pub(in crate::terminal::worker) fn get_cwd(&self) -> Option<&OsString> {
        self.cwd.as_ref()
    }
}

#[derive(Serialize, Deserialize)]
struct Exec {
    program: OsString,
    argv: Vec<OsString>,
    env: BTreeMap<OsString, OsString>,
}

impl Exec {
    fn resolve(mut builder: CommandBuilder) -> io::Result<Self> {
        fn executable(path: &Path) -> bool {
            !path.is_dir()
                && CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| {
                    // SAFETY: path is a live C string.
                    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
                })
        }
        let name = Path::new(builder.argv.first().ok_or(io::ErrorKind::InvalidInput)?);
        let program = if name.is_absolute() || name.starts_with(".") || name.starts_with("..") {
            executable(name).then(|| name.to_path_buf())
        } else {
            builder
                .get_env("PATH")
                .into_iter()
                .flat_map(std::env::split_paths)
                .map(|directory| Path::new(".").join(directory).join(name))
                .find(|candidate| executable(candidate))
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not executable", name.display()),
            )
        })?;
        if builder.get_env("SHELL").is_none() {
            // SAFETY: the holder is single-threaded and copies libc's entry.
            let shell = unsafe {
                let user = libc::getpwuid(libc::getuid());
                (!user.is_null())
                    .then(|| OsStr::from_bytes(CStr::from_ptr((*user).pw_shell).to_bytes()))
            }
            .filter(|shell| executable(Path::new(shell)))
            .unwrap_or(OsStr::new("/bin/sh"));
            builder.env("SHELL", shell);
        }
        Ok(Self {
            program: program.into_os_string(),
            argv: builder.argv,
            env: builder.env,
        })
    }
}

pub(super) struct ParkedRoot {
    control: UnixStream,
}

impl ParkedRoot {
    pub(super) fn prepare(
        command: CommandBuilder,
        size: PtySize,
    ) -> io::Result<(Self, Child, OwnedFd)> {
        let exec = Exec::resolve(command)?;
        let exec = STANDARD.encode(postcard::to_stdvec(&exec).map_err(io::Error::other)?);
        let (control, remote) = UnixStream::pair()?;
        let fd = remote.as_raw_fd();
        let (master, slave) = open_pty(size)?;
        let image = crate::process::own_image()?;
        let mut command = Command::new(image.path());
        command
            .arg(ARGUMENT)
            .arg(fd.to_string())
            .env_clear()
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe syscalls run in the child.
        unsafe {
            command.pre_exec(move || {
                crate::daemon::seal_inherited_descriptors()?;
                #[allow(clippy::cast_lossless)]
                if libc::setsid() == -1
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
                    || libc::fcntl(fd, libc::F_SETFD, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                for signum in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                ] {
                    libc::signal(signum, libc::SIG_DFL);
                }
                let mut mask = std::mem::zeroed();
                libc::sigemptyset(&mut mask);
                if libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut()) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        drop(remote);
        let deadline = Instant::now() + START_TIMEOUT;
        let prepare = || {
            crate::descriptor_frame::send_json_with_fds_until(
                &control,
                &exec,
                &[],
                deadline,
                MAX_FRAME as usize,
                0,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )
            .map_err(io::Error::other)?;
            if !crate::descriptor::wait_for_activity(control.as_fd(), libc::POLLIN, Some(deadline))?
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut ready = [0];
            (&control).read_exact(&mut ready)?;
            if ready != *b"R" {
                return Err(io::Error::other("terminal root did not prepare"));
            }
            Ok(())
        };
        if let Err(error) = prepare() {
            drop(control);
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok((Self { control }, child, master))
    }

    pub(super) fn start(
        mut self,
        daemon: Option<&UnixStream>,
        deadline: Instant,
    ) -> io::Result<Result<(), String>> {
        if let Err(error) = self.control.write_all(b"G") {
            return Ok(Err(error.to_string()));
        }
        let mut targets = [
            libc::pollfd {
                fd: self.control.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: daemon.map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let timeout = remaining
                .as_nanos()
                .div_ceil(1_000_000)
                .min(libc::c_int::MAX as u128);
            // SAFETY: these poll entries borrow two live streams.
            match unsafe { libc::poll(targets.as_mut_ptr(), 2, timeout as libc::c_int) } {
                -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
                -1 => return Err(io::Error::last_os_error()),
                0 => return Err(io::ErrorKind::TimedOut.into()),
                _ if targets[0].revents != 0 => {
                    let mut status = [0; 512];
                    let count = self.control.read(&mut status)?;
                    return if count == 0 {
                        Ok(Ok(()))
                    } else {
                        Ok(Err(String::from_utf8_lossy(&status[..count]).into_owned()))
                    };
                }
                _ => return Err(io::ErrorKind::ConnectionAborted.into()),
            }
        }
    }
}

fn open_pty(size: PtySize) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    };
    // SAFETY: both outputs are writable and owned here upon success.
    #[allow(clippy::unnecessary_mut_passed)]
    unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) == -1
        {
            return Err(io::Error::last_os_error());
        }
        let master = OwnedFd::from_raw_fd(master);
        let slave = OwnedFd::from_raw_fd(slave);
        for fd in [&master, &slave] {
            if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((master, slave))
    }
}

pub(super) fn exec_if_requested(fd: RawFd) -> ! {
    if crate::descriptor::validate_connected_unix_stream(fd).is_err() {
        std::process::exit(126);
    }
    // SAFETY: this initializer is the first owner of the inherited stream.
    let mut control = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        std::process::exit(126);
    }
    let Ok((encoded, _)) = crate::descriptor_frame::receive_json_with_fds_until::<String>(
        &control,
        Instant::now() + START_TIMEOUT,
        MAX_FRAME as usize,
        0,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    ) else {
        // The holder stopped before it authorized the recipe.
        std::process::exit(126);
    };
    let Ok(bytes) = STANDARD.decode(encoded) else {
        std::process::exit(126);
    };
    let Ok(exec) = postcard::from_bytes::<Exec>(&bytes) else {
        std::process::exit(126);
    };
    let mut grant = [0];
    if let Some((program, arguments)) = exec.argv.split_first()
        && control.write_all(b"R").is_ok()
        && control.read_exact(&mut grant).is_ok()
        && grant == *b"G"
    {
        let error = Command::new(exec.program)
            .arg0(program)
            .args(arguments)
            .env_clear()
            .envs(exec.env)
            .exec();
        let _ = control.write_all(error.to_string().as_bytes());
    }
    std::process::exit(126);
}
