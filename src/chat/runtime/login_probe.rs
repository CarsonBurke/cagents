//! One active sign-in check per Antigravity actor. A check opens an isolated
//! session on the daemon so it never changes the actor's conversation.
use super::{Event, ProcessSpec};
use std::{
    collections::BTreeMap,
    io::Write,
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
    program: String,
    directory: PathBuf,
    environment: BTreeMap<String, String>,
}

struct Pending {
    failure: String,
    result: crossbeam_channel::Receiver<Result<(), String>>,
    _cancel: tokio::sync::oneshot::Sender<()>,
}

impl Probe {
    pub(super) fn new(spec: &ProcessSpec, wake: &UnixStream) -> std::io::Result<Self> {
        let mut environment = spec.environment.clone();
        environment.remove(crate::agent_execution::AUTHORITY_ENV);
        Ok(Self {
            launch: Arc::new(Launch {
                program: spec.program.clone(),
                directory: spec.working_directory.clone(),
                environment,
            }),
            wake: wake.try_clone()?,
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
                                &program, &launch.environment, &version,
                            ) => result,
                            _ = cancelled => Err("Antigravity's sign-in check was cancelled".into()),
                        }
                    })
                };
                if send.send(verify()).is_ok() {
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
}

impl Launch {
    fn executable(&self) -> Result<PathBuf, String> {
        let program = Path::new(&self.program);
        if self.program.contains('/') {
            return Ok(self.directory.join(program));
        }
        let path = self.environment.get("PATH").and_then(|path| {
            std::env::join_paths(std::env::split_paths(path).map(|dir| self.directory.join(dir)))
                .ok()
        });
        crate::account::probe::find_executable(&self.program, path.as_deref())
            .ok_or_else(|| "The running Antigravity executable could not be found".into())
    }
}
