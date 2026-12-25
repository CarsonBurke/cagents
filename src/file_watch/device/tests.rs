use super::*;
use std::sync::mpsc;

/// A device whose daemon watches as it should, minus the link and the files.
#[derive(Default)]
struct Device(Mutex<Files>, Condvar);

#[derive(Default)]
struct Files {
    versions: BTreeMap<Target, u32>,
    requests: Vec<Request>,
    holding: usize,
    down: bool,
    outdated: bool,
    /// What it doesn't watch yet.
    starting: BTreeSet<Target>,
}

impl Device {
    fn watches(self: &Arc<Self>) -> Arc<DeviceWatches> {
        let device = self.clone();
        DeviceWatches::asking(move |request, cancel| device.answer(request, cancel))
    }

    fn files(&self) -> MutexGuard<'_, Files> {
        self.0.lock().unwrap()
    }

    fn change(&self, change: impl FnOnce(&mut Files)) {
        change(&mut self.files());
        self.1.notify_all();
    }

    fn edit(&self, target: &Target) {
        self.change(|files| *files.versions.entry(target.clone()).or_default() += 1);
    }

    fn until(&self, what: impl Fn(&Files) -> bool) {
        let (files, waited) = self
            .1
            .wait_timeout_while(self.files(), Duration::from_secs(20), |files| !what(files))
            .unwrap();
        assert!(!waited.timed_out(), "asked: {:?}", files.requests);
    }

    fn answer(&self, request: &Request, cancel: &CancellationToken) -> Result<Reply, Unanswered> {
        let mut files = self.files();
        files.requests.push(request.clone());
        files.holding += 1;
        let until = Instant::now() + request.hold();
        self.1.notify_all();
        let answer = loop {
            if files.outdated {
                break Err(Unanswered::Outdated("studio is too old".into()));
            }
            if files.down || cancel.is_cancelled() {
                break Err(Unanswered::Unreached("the link is down".into()));
            }
            let observed: Vec<_> = request
                .targets
                .iter()
                .map(|watched| {
                    if files.starting.contains(&watched.target) {
                        return Observed::Waiting;
                    }
                    let version = files.versions.get(&watched.target).copied();
                    Observed::At(version.unwrap_or_default().to_string())
                })
                .collect();
            if request
                .targets
                .iter()
                .zip(&observed)
                .any(|(watched, observed)| watched.seen.as_ref() != Some(observed))
                || Instant::now() >= until
            {
                break Ok(Reply { observed });
            }
            // A cancelled request is noticed between two looks at the files.
            files = self
                .1
                .wait_timeout(files, Duration::from_millis(5))
                .unwrap()
                .0;
        };
        files.holding -= 1;
        self.1.notify_all();
        answer
    }
}

fn watch(watches: &Arc<DeviceWatches>) -> (DeviceWatch, mpsc::Receiver<()>) {
    let (changed, receiver) = mpsc::channel();
    let watch = watches.watch(move || {
        let _ = changed.send(());
    });
    (watch, receiver)
}

const SOON: Duration = Duration::from_secs(20);

fn file(name: &str) -> Target {
    Target::File(format!("/project/{name}").into())
}

/// Everything a window watches is one request, held while nothing happens,
/// and a change is told only to whoever shows it.
#[test]
fn a_window_holds_one_request_for_all_it_watches() {
    let device = Arc::new(Device::default());
    let watches = device.watches();
    let (notes, notes_changed) = watch(&watches);
    let (plan, plan_changed) = watch(&watches);
    notes.arm(vec![file("notes.md")]);
    plan.arm(vec![file("plan.md"), Target::Folder("/project".into())]);
    assert!(notes.live() && plan.live(), "armed once it returns");
    device.until(|files| {
        files.holding == 1
            && files.requests.last().is_some_and(|request| {
                request.targets.len() == 3
                    && request.targets.iter().all(|watched| watched.seen.is_some())
            })
    });
    let asked = device.files().requests.len();
    assert_eq!((notes.revision(), plan.revision()), (0, 0));

    // Reading the same file again asks for nothing.
    notes.arm(vec![file("notes.md")]);
    assert_eq!(device.files().requests.len(), asked);

    device.edit(&file("plan.md"));
    plan_changed.recv_timeout(SOON).unwrap();
    assert_eq!((notes.revision(), plan.revision()), (0, 1));
    assert!(notes_changed.try_recv().is_err());

    drop(plan);
    device.edit(&file("notes.md"));
    notes_changed.recv_timeout(SOON).unwrap();
    drop(notes);
    device.until(|files| files.holding == 0);
}

/// A window that lost its device hears afterwards what changed meanwhile,
/// and says nothing of the outage itself: the window already does.
#[test]
fn a_change_made_while_the_link_was_down_is_heard_when_it_is_back() {
    let device = Arc::new(Device::default());
    let watches = device.watches();
    let (notes, changed) = watch(&watches);
    notes.arm(vec![file("notes.md")]);
    device.until(|files| files.holding == 1);
    device.change(|files| files.down = true);
    device.until(|files| files.holding == 0);
    while notes.live() {
        std::thread::yield_now();
    }
    assert_eq!(notes.error(), None);
    assert!(changed.try_recv().is_err());

    device.change(|files| {
        files.down = false;
        files.versions.insert(file("notes.md"), 7);
    });
    changed.recv_timeout(SOON).unwrap();
    assert_eq!(notes.revision(), 1);
    while !notes.live() {
        std::thread::yield_now();
    }
}

#[test]
fn a_device_too_old_to_watch_says_so_once() {
    let device = Arc::new(Device::default());
    device.change(|files| files.outdated = true);
    let watches = device.watches();
    let (notes, changed) = watch(&watches);
    notes.arm(vec![file("notes.md")]);
    changed.recv_timeout(SOON).unwrap();
    assert_eq!(notes.error().as_deref(), Some("studio is too old"));
    assert!(!notes.live());

    // The person updates it and tries again.
    device.change(|files| files.outdated = false);
    notes.arm(vec![file("notes.md")]);
    changed.recv_timeout(SOON).unwrap();
    assert_eq!(notes.error(), None);
    assert!(notes.live());
}

/// A checkout takes the device a while to watch. Files opened meanwhile are
/// followed at once, and whoever shows the checkout reads it again after.
#[test]
fn a_checkout_that_is_not_watched_yet_holds_no_file_up() {
    let device = Arc::new(Device::default());
    let project = Target::Checkout("/project".into());
    device.change(|files| {
        files.starting.insert(project.clone());
    });
    let watches = device.watches();
    let (changes, changed) = watch(&watches);
    changes.arm(vec![project.clone()]);
    assert!(!changes.live());
    assert_eq!(changes.error(), None);

    let started = Instant::now();
    let (notes, _) = watch(&watches);
    notes.arm(vec![file("notes.md")]);
    assert!(notes.live());
    assert!(started.elapsed() < ARMED_WITHIN);
    assert!(changed.try_recv().is_err());

    device.change(|files| {
        files.starting.clear();
    });
    changed.recv_timeout(SOON).unwrap();
    assert!(changes.live());
    // Lost for a moment, it is told of again once it is watched again.
    let revision = changes.revision();
    device.change(|files| {
        files.starting.insert(project);
    });
    while changes.live() {
        std::thread::yield_now();
    }
    assert_eq!(changes.revision(), revision);
    device.change(|files| files.starting.clear());
    changed.recv_timeout(SOON).unwrap();
    assert_eq!(changes.error(), None);
}

/// A file too large for its link loses the device again and again. The
/// others are followed meanwhile, and it is read again after a while.
#[test]
fn a_read_that_lost_the_device_holds_no_other_file_up() {
    let device = Arc::new(Device::default());
    let watches = device.watches();
    let (film, film_changed) = watch(&watches);
    let (notes, notes_changed) = watch(&watches);
    film.arm(vec![file("film.mp4")]);
    notes.arm(vec![file("notes.md")]);
    let lost = Instant::now();
    film.missed();
    assert!(!film.live() && notes.live());
    device.until(|files| {
        files.holding == 1
            && files.requests.last().is_some_and(|request| {
                request.targets.len() == 1
                    && request.hold() <= RETRY_MISSED + Duration::from_secs(1)
            })
    });
    device.edit(&file("notes.md"));
    notes_changed.recv_timeout(SOON).unwrap();
    assert!(lost.elapsed() < RETRY_MISSED);
    assert!(film_changed.try_recv().is_err());

    film_changed.recv_timeout(SOON).unwrap();
    assert!(lost.elapsed() >= RETRY_MISSED);
    assert!(film.live());
    assert_eq!((film.revision(), notes.revision()), (1, 1));
}

/// The answer a watch is owed is given at once, and once: a log that moved on
/// by then is asked about like any other after it.
#[test]
fn a_file_that_changed_while_it_was_left_out_is_asked_for_at_once_only_once() {
    let device = Arc::new(Device::default());
    let watches = device.watches();
    let (log, log_changed) = watch(&watches);
    log.arm(vec![file("build.log")]);
    let before = device.files().requests.len();
    log.missed();
    device.edit(&file("build.log"));
    log_changed.recv_timeout(SOON).unwrap();
    device.until(|files| {
        files.holding == 1
            && files
                .requests
                .last()
                .is_some_and(|request| request.targets[0].seen == Some(Observed::At("1".into())))
    });
    let at_once = device.files().requests[before..]
        .iter()
        .filter(|request| request.targets[0].seen.is_none())
        .count();
    assert_eq!(at_once, 1);
    assert!(log.live());
}

#[test]
fn a_read_that_keeps_losing_the_device_is_tried_less_and_less_often() {
    let now = Instant::now();
    let mut entry = Entry {
        watch: Weak::new(),
        targets: BTreeSet::new(),
        refusal: None,
        owed: false,
        missed: None,
        resumes: None,
    };
    let waits: Vec<_> = (0..8).map(|_| entry.miss(now).as_secs()).collect();
    assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
    let later = now + RETRY_MISSED_LAST * 2;
    assert_eq!(entry.miss(later), RETRY_MISSED);
}

/// A device refuses the whole request over one path it can't watch, which
/// would leave every other file of the window unwatched too.
#[test]
fn a_path_no_computer_watches_says_so_and_holds_no_file_up() {
    let device = Arc::new(Device::default());
    let watches = device.watches();
    let (indirect, indirect_changed) = watch(&watches);
    indirect.arm(vec![file("../other/notes.md")]);
    assert!(indirect.error().unwrap().contains("/project/../other"));
    indirect_changed.recv_timeout(SOON).unwrap();
    assert!(!indirect.live());

    let (mixed, mixed_changed) = watch(&watches);
    mixed.arm(vec![file("plan.md"), file("../plan.md")]);
    let (notes, _) = watch(&watches);
    notes.arm(vec![file("notes.md")]);
    assert!(notes.live() && notes.error().is_none());
    assert!(!mixed.live() && mixed.error().is_some());
    device.until(|files| files.holding == 1);
    for request in &device.files().requests {
        assert!(Request::decode(&request.encode().unwrap()).is_ok());
    }

    // The part of it that is watched is still followed.
    let before = mixed.revision();
    while mixed_changed.try_recv().is_ok() {}
    device.edit(&file("plan.md"));
    mixed_changed.recv_timeout(SOON).unwrap();
    assert!(mixed.revision() > before && mixed.error().is_some());

    // Shown by a direct path, it is watched as any other file is.
    indirect.arm(vec![file("notes.md")]);
    assert!(indirect.live() && indirect.error().is_none());
}

/// Whoever shows a file reads it again when its watch changes what it says,
/// and arms it again then: two reasons in turn would never settle.
#[test]
fn a_path_no_computer_watches_settles_on_a_device_too_old_to_watch() {
    let device = Arc::new(Device::default());
    device.change(|files| files.outdated = true);
    let watches = device.watches();
    let (notes, _) = watch(&watches);
    notes.arm(vec![file("notes.md")]);
    let (mixed, changed) = watch(&watches);
    mixed.arm(vec![file("plan.md"), file("../plan.md")]);
    changed.recv_timeout(SOON).unwrap();
    for _ in 0..2 {
        mixed.arm(vec![file("plan.md"), file("../plan.md")]);
        assert!(mixed.error().unwrap().contains("/project/../plan.md"));
        assert!(changed.try_recv().is_err());
    }
}
