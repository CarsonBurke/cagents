//! Have the provider copy its conversation into another beside the running one.
use super::{ChildGuard, Event, ProcessSpec, TransportSpec, spawn_provider};
use crate::chat::protocol::{BRANCH_FAILED, Branch};
use std::{
    io::{Read, Write as _},
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Longer than a provider takes to start and copy the longest conversation.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The most of its output that is read: one short result.
const OUTPUT: u64 = 1024 * 1024;

pub(super) struct Branching {
    spec: Arc<ProcessSpec>,
    wake: UnixStream,
    pending: Option<Pending>,
}

struct Pending {
    result: crossbeam_channel::Receiver<Result<String, String>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Branching {
    pub(super) fn new(spec: &ProcessSpec, wake: &UnixStream) -> std::io::Result<Self> {
        Ok(Self {
            spec: Arc::new(spec.clone()),
            wake: wake.try_clone()?,
            pending: None,
        })
    }

    pub(super) fn start(&mut self, branch: Branch) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("A new chat is already being started from this one".into());
        }
        let mut wake = self.wake.try_clone().map_err(|error| error.to_string())?;
        let spec = self.spec.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (send, result) = crossbeam_channel::bounded(1);
        std::thread::Builder::new()
            .name("chat-branch".into())
            .spawn(move || {
                let outcome = run(&spec, &branch, &stopped);
                if send.send(outcome).is_ok() {
                    // A full wake pipe already has a queued notification.
                    let _ = wake.write(&[1]);
                }
            })
            .map_err(|error| error.to_string())?;
        self.pending = Some(Pending { result, stop });
        Ok(())
    }

    pub(super) fn completed(&mut self) -> Option<Event> {
        let result = match self.pending.as_ref()?.result.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err(BRANCH_FAILED.into()),
        };
        self.pending = None;
        Some(match result {
            Ok(id) => Event::Forked(id),
            Err(reason) => Event::Unbranched(reason),
        })
    }
}

fn run(spec: &ProcessSpec, branch: &Branch, stop: &AtomicBool) -> Result<String, String> {
    let point = branch.point()?;
    let mut spec = spec.clone();
    spec.transport = TransportSpec::JsonLines;
    spec.arguments = branch.arguments(&point);
    let output = copy(&spec, stop).map_err(|error| {
        tracing::warn!(%error, "the provider did not branch a conversation");
        BRANCH_FAILED
    })?;
    branch.made(&point, &output)
}

/// What the process `spec` starts writes, once it has ended by itself.
fn copy(spec: &ProcessSpec, stop: &AtomicBool) -> Result<Vec<u8>, String> {
    let mut child =
        spawn_provider(spec, stop, None, false)?.ok_or("Provider process unavailable")?;
    // Nothing is said to it, and it waits to hear so.
    drop(child.child.stdin.take());
    let stdout = child.child.stdout.take().ok_or("No provider output")?;
    let stderr = child.child.stderr.take().ok_or("No provider errors")?;
    std::thread::scope(|scope| {
        let output = scope.spawn(move || read(stdout));
        let errors = scope.spawn(move || read(stderr));
        let ended = wait(&child, stop);
        // Its whole group ends with it, so nothing holds the pipes open.
        let closed = child.terminate();
        let output = output.join().map_err(|_| "Output reader failed")?;
        let errors = errors.join().map_err(|_| "Error reader failed")?;
        closed.map_err(|error| error.to_string())?;
        if ended?.success() {
            Ok(output)
        } else {
            let errors = String::from_utf8_lossy(&errors);
            Err(errors.lines().next().unwrap_or("It failed").to_owned())
        }
    })
}

fn read(from: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Err(error) = from.take(OUTPUT).read_to_end(&mut bytes) {
        tracing::debug!(%error, "cannot read what a branching provider wrote");
    }
    bytes
}

fn wait(child: &ChildGuard, stop: &AtomicBool) -> Result<std::process::ExitStatus, String> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child
            .observe_exit_within(Duration::from_millis(250))
            .map_err(|error| error.to_string())?
        {
            return Ok(status);
        }
        if stop.load(Ordering::Acquire) {
            return Err("The chat closed first".into());
        }
        if Instant::now() >= deadline {
            return Err("It took too long".into());
        }
    }
}
