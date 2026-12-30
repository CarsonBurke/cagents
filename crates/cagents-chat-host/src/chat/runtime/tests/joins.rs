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
    assert!(workers.reserve().is_err());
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

#[test]
fn a_panicked_final_update_leaves_a_dropped_worker_unconfirmed() {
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
        drop(handle);
        let result = workers.wait_until(Instant::now() + WAIT);
        assert_eq!(workers.pending(), 0);
        assert!(result.unwrap_err().contains("without confirming"));
    }
}
