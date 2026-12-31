use super::*;

fn reader(
    workers: &LocalWorkers,
    directory: &std::path::Path,
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> LocalHandle {
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::History,
        program: "unused".into(),
        arguments: Vec::new(),
        working_directory: directory.into(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    LocalHandle::start_inner(
        workers,
        spec,
        Box::new(Echo),
        initial,
        store,
        None,
        None,
        notify,
    )
    .unwrap()
}

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn a_worker_can_give_up_its_last_handle_in_its_own_update() {
    let workers = LocalWorkers::default();
    let directory = tempfile::tempdir().unwrap();
    let release = hold_history_reader(directory.path());
    let owner = Arc::new(Mutex::new(None));
    let last = owner.clone();
    let handle = reader(&workers, directory.path(), move |_| {
        drop(last.lock().unwrap().take());
    });
    let store = Arc::downgrade(&handle.0.store);
    *owner.lock().unwrap() = Some(handle);
    workers.seal();
    assert!(workers.reserve(false).is_err());
    assert!(workers.wait_until(Instant::now()).is_err());
    drop(release);
    workers.wait_until(Instant::now() + WAIT).unwrap();
    assert!(owner.lock().unwrap().is_none());
    assert!(store.upgrade().is_none());
}

/// Closing a chat can leave its last usable snapshot resident. Its
/// eventual owner can still drop that snapshot under the host lock.
#[test]
fn even_a_joined_actors_final_resources_drop_off_the_caller() {
    struct Observer(crossbeam_channel::Sender<thread::ThreadId>);
    impl Drop for Observer {
        fn drop(&mut self) {
            let _ = self.0.send(thread::current().id());
        }
    }
    let workers = LocalWorkers::default();
    let directory = tempfile::tempdir().unwrap();
    let (sender, disposed) = crossbeam_channel::bounded(1);
    let observer = Observer(sender);
    let handle = reader(&workers, directory.path(), move |_| {
        let _ = &observer;
    });
    handle.close().unwrap();
    workers.wait_until(Instant::now()).unwrap();
    assert!(disposed.is_empty());
    drop(handle);
    assert_ne!(disposed.recv_timeout(WAIT).unwrap(), thread::current().id());
}

/// A thread's body and even JoinHandle::is_finished can precede its last
/// thread-local destructor. Neither may release the store or satisfy exit.
#[test]
fn the_store_and_drain_wait_for_the_actual_join_in_either_order() {
    struct Pause(
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    );
    impl Drop for Pause {
        fn drop(&mut self) {
            let _ = self.0.send(());
            let _ = self.1.recv_timeout(WAIT);
        }
    }
    thread_local! {
        static EXIT: std::cell::OnceCell<Pause> = const { std::cell::OnceCell::new() };
    }
    for dropped_first in [false, true] {
        let workers = LocalWorkers::default();
        let directory = tempfile::tempdir().unwrap();
        let release = hold_history_reader(directory.path());
        let (ending, ended) = crossbeam_channel::bounded(1);
        let (resume, paused) = crossbeam_channel::bounded(1);
        let handle = reader(&workers, directory.path(), move |_| {
            EXIT.with(|slot| {
                slot.get_or_init(|| Pause(ending.clone(), paused.clone()));
            });
        });
        let store = Arc::downgrade(&handle.0.store);
        handle.request_stop();
        let mut handle = Some(handle);
        if dropped_first {
            drop(handle.take());
        }
        drop(release);
        ended.recv_timeout(WAIT).unwrap();
        drop(handle);
        assert!(workers.wait_until(Instant::now()).is_err());
        assert!(store.upgrade().is_some());
        drop(resume);
        workers.wait_until(Instant::now() + WAIT).unwrap();
        assert!(store.upgrade().is_none());
    }
}

/// It had no provider, so nothing of it can still run.
#[test]
fn a_reader_that_panicked_has_ended() {
    for explicit in [false, true] {
        let workers = LocalWorkers::default();
        let directory = tempfile::tempdir().unwrap();
        let release = hold_history_reader(directory.path());
        let handle = reader(&workers, directory.path(), |update| {
            if matches!(update, Update::Observed { .. }) {
                panic!("fixture final update");
            }
        });
        drop(release);
        if explicit {
            handle.close().unwrap();
            assert!(handle.is_completed());
            handle.close().unwrap();
        }
        drop(handle);
        workers.wait_until(Instant::now() + WAIT).unwrap();
        assert_eq!(workers.pending(), 0);
    }
}

/// Passes on which process its provider says it is, then holds the worker
/// until told to go on.
struct Held(
    crossbeam_channel::Sender<libc::pid_t>,
    crossbeam_channel::Receiver<()>,
);

impl Adapter for Held {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step::default())
    }
    fn command(&mut self, _: Command) -> Result<Step, String> {
        Err("no commands in this fixture".into())
    }
    fn receive(&mut self, frame: serde_json::Value) -> Result<Step, String> {
        let _ = self.0.send(frame["pid"].as_i64().unwrap() as _);
        let _ = self.1.recv_timeout(WAIT);
        Ok(Step::default())
    }
}

/// Runs a provider that ends when its input does.
fn provider(
    workers: &LocalWorkers,
    directory: &std::path::Path,
    adapter: Held,
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> LocalHandle {
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "echo \"{\\\"pid\\\":$$}\"; exec cat".into()],
        working_directory: directory.into(),
        environment: BTreeMap::new(),
    };
    let mut initial = Step::default();
    let store = preflight(&spec, &mut initial).unwrap();
    LocalHandle::start_inner(
        workers,
        spec,
        Box::new(adapter),
        initial,
        store,
        None,
        None,
        notify,
    )
    .unwrap()
}

/// An adapter that holds nothing up.
fn unheld() -> Held {
    Held(
        crossbeam_channel::bounded(1).0,
        crossbeam_channel::bounded(1).1,
    )
}

#[test]
fn a_provider_worker_that_panicked_stays_unconfirmed() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum End {
        Dropped,
        Closed,
        Held,
    }
    for end in [End::Dropped, End::Closed, End::Held] {
        let workers = LocalWorkers::default();
        let directory = tempfile::tempdir().unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let fails = armed.clone();
        let handle = provider(&workers, directory.path(), unheld(), move |_| {
            if fails.load(Ordering::Acquire) {
                panic!("fixture final update");
            }
        });
        workers.confirmed().unwrap();
        armed.store(true, Ordering::Release);
        match end {
            End::Dropped => {}
            End::Closed => {
                assert!(handle.close().unwrap_err().contains("unconfirmed"));
                // A later cleanup receipt can clear the original diagnostic.
                // The join result must survive independently of that text.
                handle.0.failure.lock().unwrap().take();
                assert!(
                    handle
                        .close()
                        .unwrap_err()
                        .contains("did not shut down cleanly")
                );
                // Normal shutdown retains its inventory. A joined panic must
                // report failure even if nobody drops this handle before exit.
                assert_eq!(workers.pending(), 0);
                assert!(
                    workers
                        .wait_until(Instant::now())
                        .unwrap_err()
                        .contains("without confirming")
                );
            }
            End::Held => {
                // Nobody closes it, yet an update must know.
                handle.request_stop();
                crate::test_timing::eventually("the worker reports its own failure", || {
                    workers.confirmed().is_err()
                });
                assert_eq!(workers.pending(), 1);
            }
        }
        drop(handle);
        let result = workers.wait_until(Instant::now() + WAIT);
        assert_eq!(workers.pending(), 0, "{end:?}");
        assert!(result.unwrap_err().contains("without confirming"));
    }
}

/// Nothing panics here: the provider's teardown itself fails, since
/// something else has already collected its process.
#[cfg(target_os = "linux")]
#[test]
fn a_provider_whose_teardown_failed_stays_unconfirmed() {
    let workers = LocalWorkers::default();
    let directory = tempfile::tempdir().unwrap();
    let (started, starting) = crossbeam_channel::bounded(1);
    let (resume, held) = crossbeam_channel::bounded(1);
    let handle = provider(&workers, directory.path(), Held(started, held), |_| {});
    let pid = starting.recv_timeout(WAIT).unwrap();
    // SAFETY: the provider is this process's own unreaped child.
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
        assert_eq!(libc::waitpid(pid, std::ptr::null_mut(), 0), pid);
    }
    drop(resume);
    crate::test_timing::eventually("the worker reports its own failure", || {
        workers.confirmed().is_err()
    });
    assert!(handle.close().is_err());
    assert!(!handle.is_completed());
    drop(handle);
    assert!(
        workers
            .wait_until(Instant::now() + WAIT)
            .unwrap_err()
            .contains("without confirming")
    );
}

/// An update preserves what it finds still marked durable. A chat closed
/// before then has nothing left to preserve, and nothing to refuse for.
#[test]
fn a_closed_durable_chat_can_still_be_handed_over() {
    let workers = LocalWorkers::default();
    let directory = tempfile::tempdir().unwrap();
    let handle = provider(&workers, directory.path(), unheld(), |_| {});
    handle.close().unwrap();
    handle.0.state.lock().unwrap().native_continuity =
        super::super::super::NativeContinuity::Durable {
            provider_version: "1.0".into(),
        };
    handle.0.release_native.store(true, Ordering::Release);
    handle.preserve_for_restart().unwrap();
    workers.wait_until(Instant::now()).unwrap();
}
