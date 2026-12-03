//! Observations of one actual startup and its existing sole waiter.
//! A fixture can shorten the initial exchange deadline. Custody and its
//! outcome still come from the real helper and its original Child.wait.
use super::*;
use std::sync::{
    OnceLock,
    mpsc::{self, Receiver, SyncSender},
};

pub struct Spawned {
    pub process: Process,
    pub pidfd: File,
}

pub enum Event {
    Spawned(Result<Spawned, String>),
    Reaped(Result<std::process::ExitStatus, String>),
}

struct Registration {
    id: uuid::Uuid,
    source: Source,
    context: Arc<OnceLock<Arc<ExecutionContext>>>,
    signals: Signals,
}

#[derive(Clone)]
pub(super) struct Signals {
    pub(super) events: SyncSender<Event>,
    pub(super) waiting_for_cleanup: SyncSender<()>,
    pub(super) timeout: Option<Duration>,
}

enum Source {
    Session(Box<chat::Session>),
    Directory(PathBuf),
}

static OBSERVER: Mutex<Option<Registration>> = Mutex::new(None);

pub struct Observation {
    id: uuid::Uuid,
    pub events: Receiver<Event>,
    pub context: Arc<OnceLock<Arc<ExecutionContext>>>,
    pub waiting_for_cleanup: Receiver<()>,
}

impl Observation {
    pub fn install(source: chat::Session, expected: Option<Arc<ExecutionContext>>) -> Self {
        Self::observe(Source::Session(Box::new(source)), expected, None)
    }

    pub fn install_for_directory(directory: PathBuf, timeout: Option<Duration>) -> Self {
        Self::observe(Source::Directory(directory), None, timeout)
    }

    fn observe(
        source: Source,
        expected: Option<Arc<ExecutionContext>>,
        timeout: Option<Duration>,
    ) -> Self {
        let id = uuid::Uuid::new_v4();
        let (events, observed) = mpsc::sync_channel(2);
        let (waiting_for_cleanup, waiting) = mpsc::sync_channel(1);
        let context = Arc::new(expected.map_or_else(OnceLock::new, OnceLock::from));
        let mut registration = OBSERVER.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            registration.is_none(),
            "one exact startup observer per fixture"
        );
        *registration = Some(Registration {
            id,
            source,
            context: context.clone(),
            signals: Signals {
                events,
                waiting_for_cleanup,
                timeout,
            },
        });
        Self {
            id,
            events: observed,
            context,
            waiting_for_cleanup: waiting,
        }
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        let mut registration = OBSERVER.lock().unwrap_or_else(|p| p.into_inner());
        if registration
            .as_ref()
            .is_some_and(|value| value.id == self.id)
        {
            registration.take();
        }
    }
}

pub(super) fn matching(
    source: &chat::Session,
    context: Option<&Arc<ExecutionContext>>,
) -> Option<Signals> {
    let registration = OBSERVER.lock().unwrap_or_else(|p| p.into_inner());
    registration.as_ref().and_then(|value| {
        let matches = match &value.source {
            Source::Session(expected) => expected.as_ref() == source,
            Source::Directory(expected) => expected == &source.launch.recipe.working_directory,
        };
        let context = context.filter(|_| matches)?;
        Arc::ptr_eq(value.context.get_or_init(|| context.clone()), context)
            .then(|| value.signals.clone())
    })
}

pub(super) fn capture(child: &std::process::Child) -> Result<Spawned, String> {
    let process = Process::read(child.id() as i32).map_err(|error| error.to_string())?;
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let pidfd = unsafe { File::from_raw_fd(raw as i32) };
    if Process::read(process.pid).map_err(|error| error.to_string())? != process {
        return Err("The observed startup helper changed before pinning".into());
    }
    Ok(Spawned { process, pidfd })
}
