//! Check the running Antigravity actor's account without sending a prompt.
use super::{Event, ProcessSpec};
use crate::account::scope::LaunchAccountScope;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::Write as _,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) struct Probe {
    launch: Arc<Launch>,
    wake: UnixStream,
    pending: Option<Pending>,
}

struct Launch {
    scope: LaunchAccountScope,
    program: String,
    cwd: PathBuf,
    environment: BTreeMap<String, String>,
    selected_home: Option<PathBuf>,
}

struct Pending {
    failure: String,
    result: crossbeam_channel::Receiver<Result<(), String>>,
    _cancel: tokio::sync::oneshot::Sender<()>,
}

impl Probe {
    pub(super) fn new(
        spec: &ProcessSpec,
        scope: &LaunchAccountScope,
        wake: &UnixStream,
    ) -> Result<Self, String> {
        let selected_home =
            crate::agent::antigravity::selected_home(&spec.arguments)?.map(Path::to_path_buf);
        Ok(Self {
            launch: Arc::new(Launch {
                scope: scope.clone(),
                program: spec.program.clone(),
                cwd: spec.working_directory.clone(),
                environment: spec.environment.clone(),
                selected_home,
            }),
            wake: wake.try_clone().map_err(|error| error.to_string())?,
            pending: None,
        })
    }

    pub(super) fn start(&mut self, failure: String, version: &str) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("Antigravity is already checking its sign-in".into());
        }
        let launch = Arc::clone(&self.launch);
        let version = version.to_owned();
        let mut wake = self.wake.try_clone().map_err(|error| error.to_string())?;
        let (send, result) = crossbeam_channel::bounded(1);
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("cagents-antigravity-login".into())
            .spawn(move || {
                let verify = || {
                    let program = launch.executable()?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|_| "Antigravity's sign-in check could not start")?;
                    runtime.block_on(async {
                        tokio::select! {
                            result = crate::account::probe::verify_antigravity_sign_in(
                                &program, &launch.environment, launch.selected_home.as_deref(), &launch.scope, &version,
                            ) => result,
                            _ = cancelled => Err("Antigravity's sign-in check was cancelled".into()),
                        }
                    })
                };
                if send.send(verify()).is_ok() {
                    // A full wake pipe already has a queued notification.
                    let _ = wake.write(&[1]);
                }
            })
            .map_err(|_| "Antigravity's sign-in check could not start")?;
        self.pending = Some(Pending {
            failure,
            result,
            _cancel: cancel,
        });
        Ok(())
    }

    pub(super) fn completed(&mut self) -> Option<Event> {
        let result = match self.pending.as_ref()?.result.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                Err("Antigravity's sign-in check stopped without a reply".into())
            }
        };
        let failure = self.pending.take()?.failure;
        Some(match result {
            Ok(()) => Event::LoginRecovered { failure },
            Err(detail) => {
                tracing::debug!(%detail, "Antigravity sign-in could not be confirmed");
                Event::LoginVerificationFailed {
                    failure,
                    detail: String::new(),
                }
            }
        })
    }

    pub(super) fn cancel(&mut self) {
        self.pending = None;
    }
}

impl Launch {
    fn executable(&self) -> Result<PathBuf, String> {
        if self.program.contains('/') {
            return Ok(self.cwd.join(&self.program));
        }
        let path = self
            .environment
            .get("PATH")
            .map_or(OsStr::new("/usr/bin:/bin"), OsStr::new);
        let path = std::env::join_paths(std::env::split_paths(path).map(|dir| self.cwd.join(dir)))
            .map_err(|_| "Antigravity's launch path could not be verified")?;
        crate::account::probe::find_executable(&self.program, Some(&path))
            .ok_or_else(|| "The running Antigravity executable could not be found".into())
    }
}
