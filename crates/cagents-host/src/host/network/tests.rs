use super::*;
use crate::{
    device::Device,
    host::service::test_host,
    install::{
        Checked,
        network::{Ask, GO, HELLO, PREPARE, WATCH},
    },
};
use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};
use tempfile::TempDir;

/// This computer with 0.2.20 to 0.2.22, and one that is linked.
struct World {
    host: SharedHost,
    network: Network,
    trees: Vec<Tree>,
    /// What the linked one was asked.
    asked: Arc<Mutex<Vec<Ask>>>,
    now: Instant,
    _folder: Arc<TempDir>,
}

struct Phone(Arc<Mutex<Vec<Ask>>>);

impl links::Line for Phone {
    fn ask(&mut self, ask: &Ask) -> io::Result<()> {
        self.0.lock().unwrap().push(ask.clone());
        Ok(())
    }
}

fn mac(aims: &[Target]) -> Result<Vec<(Linked, Vec<Target>)>, String> {
    let device = Device {
        name: "mac".into(),
        host: "mac".into(),
        executable: "cagents".into(),
    };
    let mac = Linked {
        device,
        also: Vec::new(),
        together: true,
    };
    Ok(vec![(mac, aims.to_vec())])
}

fn nobody(_: &[Target]) -> Result<Vec<(Linked, Vec<Target>)>, String> {
    Ok(Vec::new())
}

fn unreadable(_: &[Target]) -> Result<Vec<(Linked, Vec<Target>)>, String> {
    Err("devices.json is damaged".into())
}

impl World {
    /// Everybody is offered 0.2.21, which is ready here, and 0.2.20 runs.
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let prefix = folder.path().join("install");
        let private = |path: &Path| {
            fs::create_dir_all(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        private(&prefix);
        private(&prefix.join("versions"));
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        let install = Install::at(&prefix).unwrap();
        let trees: Vec<_> = ["0.2.20", "0.2.21", "0.2.22"]
            .map(|version| {
                let bin = prefix.join("versions").join(version).join("bin");
                private(&bin);
                for program in ["cagents", "cagentsd"] {
                    let program = bin.join(program);
                    fs::write(&program, "").unwrap();
                    fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
                }
                install.tree(version).unwrap()
            })
            .into();
        let lock = install.lock().unwrap();
        install.select(&lock, &trees[0]).unwrap();
        install.set_next(&lock, Some(&trees[1])).unwrap();
        drop(lock);
        let world = Self::running(0, install, trees, Arc::new(folder), None);
        world.offers(Some("0.2.21"));
        world
    }

    /// What the last look found that everybody is offered, if it got an answer.
    fn offers(&self, version: Option<&str>) {
        let install = &self.network.install;
        let offered = |state: &mut State| {
            state.checked = Some(Checked {
                at: 1,
                version: version.map(Into::into),
                error: None,
            });
        };
        let lock = install.lock().unwrap();
        install.update_state(&lock, offered).unwrap();
    }

    fn running(
        running: usize,
        install: Install,
        trees: Vec<Tree>,
        folder: Arc<TempDir>,
        before: Option<PathBuf>,
    ) -> Self {
        let host = test_host();
        host.services().supervisor().is_after(before);
        let asked = Arc::<Mutex<Vec<Ask>>>::default();
        let phone = Arc::clone(&asked);
        let dial = move |_: u64, _: &Device| {
            Ok(Box::new(Phone(Arc::clone(&phone))) as Box<dyn links::Line>)
        };
        let network = Network::new(
            install,
            trees[running].clone(),
            Handle::idle(),
            Links::new("laptop".into(), Box::new(dial)),
            Arc::default(),
            mac,
        );
        Self {
            host,
            network,
            trees,
            asked,
            now: Instant::now(),
            _folder: folder,
        }
    }

    /// The version `running` has taken over from this one.
    fn goes_on_as(self, running: usize) -> Self {
        let before = self.network.running.program("cagentsd");
        let install = self.network.install.clone();
        Self::running(running, install, self.trees, self._folder, Some(before))
    }

    fn supervisor(&self) -> Arc<supervisor::Line> {
        self.host.services().supervisor()
    }

    fn step(&mut self) -> Status {
        self.now += TICK;
        self.network.step(&self.host, self.now);
        let mut shown = Status::default();
        let board = self.host.services().update_board();
        board.change(|status| shown = status.clone());
        shown
    }

    /// The linked computer says how it is, in its conversation `number`.
    fn hears(&mut self, number: u64, status: network::Status) {
        self.answers(
            number,
            network::Answer {
                status: Some(status),
                ..network::Answer::default()
            },
        );
    }

    fn answers(&mut self, number: u64, answer: network::Answer) {
        let mut heard = self.network.heard.lock().unwrap();
        heard.push((number, Heard::Answer(Box::new(answer))));
        drop(heard);
        self.step();
    }

    fn asked(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap();
        asked.iter().map(|ask| ask.ask.clone()).collect()
    }

    fn state(&self) -> State {
        self.network.install.state()
    }
}

fn there(version: &str) -> network::Status {
    network::Status {
        running: some(version),
        selected: some(version),
        serving: true,
        ..network::Status::default()
    }
}

#[test]
fn this_computer_goes_first_and_tells_the_others_once_all_is_well() {
    let mut world = World::new();
    assert_eq!(
        world.network.press("0.2.21", false, false),
        Ok(some("0.2.21"))
    );
    let shown = world.step();
    assert_eq!(shown.here.updating, some("0.2.21"));
    let program = world.trees[1].program("cagentsd");
    assert_eq!(world.supervisor().wanted(), Some(program));
    world.hears(1, there("0.2.20"));
    assert_eq!(world.asked(), [HELLO, PREPARE], "it only gets ready");

    let mut world = world.goes_on_as(1);
    let shown = world.step();
    assert_eq!(shown.here.updating, some("0.2.21"));
    assert_eq!(shown.here.updated, None);
    let ready = network::Status {
        ready: some("0.2.21"),
        ..there("0.2.20")
    };
    world.hears(1, ready.clone());
    assert_eq!(world.asked(), [HELLO], "it has yet to prove itself");
    world.supervisor().healthy();
    let shown = world.step();
    assert_eq!(shown.here.updated, some("0.2.20"));
    assert_eq!(shown.here.updating, None);
    world.hears(2, ready);
    assert_eq!(world.asked(), [HELLO, HELLO, GO]);

    // Its first minute is over, and it isn't the selected one yet.
    world.supervisor().is_after(None);
    world.step();
    assert!(world.network.proven);
    let state = world.state();
    assert_eq!(state.targets[0].version, "0.2.21");
}

#[test]
fn a_press_is_kept_while_nobody_knows_whom_it_is_for() {
    let mut world = World::new();
    world.network.press("0.2.21", false, false).unwrap();
    let mut world = world.goes_on_as(1);
    world.supervisor().healthy();
    world.network.ask_of = unreadable;
    world.step();
    assert_eq!(world.state().targets.len(), 1);
    // Nor while nobody knows whether it is still offered.
    world.offers(None);
    world.network.ask_of = nobody;
    world.step();
    assert_eq!(world.state().targets.len(), 1);
    world.offers(Some("0.2.21"));
    world.step();
    assert_eq!(world.state().targets, [], "it reached everybody there is");
}

#[test]
fn a_version_that_can_take_over_in_a_moment_is_not_kept_waiting() {
    let mut world = World::new();
    let again = |world: &mut World| world.network.step(&world.host, world.now).again;
    assert_eq!(again(&mut world), TICK);
    world.network.press("0.2.21", false, false).unwrap();
    world.host.lifecycle().set_shutting_down(true);
    assert_eq!(again(&mut world), HELD_UP_TICK);
    assert_eq!(world.supervisor().wanted(), None);
    assert!(world.network.trouble_cell().is_none(), "it is soon over");
    world.host.lifecycle().set_shutting_down(false);
    assert_eq!(again(&mut world), TICK);
    let program = world.trees[1].program("cagentsd");
    assert_eq!(world.supervisor().wanted(), Some(program));
    assert_eq!(again(&mut world), TICK, "it is on its way");
}

/// The version is not at fault, and the next start may do better.
#[test]
fn a_press_is_kept_while_nobody_can_start_another_version() {
    let mut world = World::new();
    world.network.press("0.2.21", false, false).unwrap();
    assert_eq!(world.step().here.updating, some("0.2.21"));
    world.supervisor().has_no_supervisor();
    let shown = world.step();
    assert_eq!(shown.here.updating, None);
    assert!(shown.here.trouble.is_some());
    assert!(world.network.trouble_cell().is_some());
    assert!(world.state().wanted.is_some());
    assert!(world.state().failed.is_empty());
}

#[test]
fn one_that_is_not_what_starts_says_why_nothing_follows() {
    let mut world = World::new();
    {
        let install = &world.network.install;
        let lock = install.lock().unwrap();
        install.keep(&lock, &world.trees[1]).unwrap();
    }
    assert_eq!(world.step().here.trouble, None, "nobody waits for anything");
    world.network.press("0.2.22", true, false).unwrap();
    let shown = world.step();
    assert_eq!(shown.here.updating, None);
    assert!(shown.here.trouble.unwrap().contains("isn't the one"));
}

/// The version that was left may have been selected in the last moment, which
/// has it forget that somebody went back.
#[test]
fn one_that_somebody_went_back_from_is_not_offered_again() {
    let mut world = World::new();
    world.network.press("0.2.21", false, false).unwrap();
    let mut left = world.goes_on_as(1);
    // Nor does a later one follow that is still being fetched.
    left.network.press("0.2.22", true, false).unwrap();
    {
        let install = &left.network.install;
        install
            .keep(&install.lock().unwrap(), &left.trees[1])
            .unwrap();
    }
    let mut world = left.goes_on_as(0);
    let shown = world.step();
    assert_eq!(shown.here.updated, some("0.2.21"));
    let state = world.state();
    assert_eq!(state.failed[0].version, "0.2.21");
    assert_eq!(state.failed[0].reason, "Somebody went back to 0.2.20");
    assert_eq!((state.wanted, state.targets), (None, Vec::new()));
}

#[test]
fn one_that_fails_is_over_also_if_an_older_one_was_wanted() {
    let mut world = World::new();
    world.network.press("0.2.21", false, false).unwrap();
    {
        let install = &world.network.install;
        let lock = install.lock().unwrap();
        install.set_next(&lock, Some(&world.trees[2])).unwrap();
    }
    assert_eq!(world.step().here.updating, some("0.2.22"));
    world.supervisor().fails("it doesn't start");
    let shown = world.step();
    assert_eq!(shown.here.updating, None);
    assert_eq!(shown.here.went_back.unwrap().version, "0.2.22");
    assert_eq!(world.state().wanted, None);
    assert_eq!(world.state().targets, []);
}

#[test]
fn pressed_for_what_runs_already_it_is_for_the_others() {
    let mut world = World::new();
    let lock = world.network.install.lock().unwrap();
    let new = world.trees[1].clone();
    world.network.install.keep(&lock, &new).unwrap();
    drop(lock);
    world.network.running = new;
    assert_eq!(world.network.press("0.2.21", false, false), Ok(None));
    world.step();
    world.hears(1, there("0.2.20"));
    assert_eq!(world.asked(), [HELLO, GO]);
    let press = world.state().targets[0].press.clone().unwrap();
    world.answers(
        1,
        network::Answer {
            go: Some(network::Accepted { accepted: true }),
            ..network::Answer::default()
        },
    );
    assert_eq!(world.asked(), [HELLO, GO, WATCH]);
    assert_eq!(world.state().targets.len(), 1);
    world.hears(
        1,
        network::Status {
            presses: vec![press],
            ..there("0.2.21")
        },
    );
    assert_eq!(world.state().targets, [], "everybody has it");
}

/// Only what somebody named is fetched although nobody is offered it.
#[test]
fn a_version_is_only_looked_for_by_name_if_somebody_named_it() {
    for named in [false, true] {
        let mut world = World::new();
        world.network.press("0.2.23", named, false).unwrap();
        assert_eq!(world.state().wanted.unwrap().named, named);
        world.step();
        assert!(world.network.handle.preparing().is_some());
    }
}

#[test]
fn it_follows_a_linked_computer_that_runs_what_is_ready_here() {
    let mut world = World::new();
    world.step();
    world.hears(1, there("0.2.21"));
    let wanted = world.state().wanted.unwrap();
    assert_eq!((wanted.version, wanted.by), ("0.2.21".into(), some("mac")));
    assert!(world.supervisor().wanted().is_some());
}

fn seen() -> Seen {
    Seen {
        running: "0.2.20".into(),
        wanted: None,
        coming: None,
        on_trial: false,
        offer: None,
        nightly: false,
        preparing: None,
        checked: true,
        back: None,
        skipped: None,
        trouble: None,
    }
}

fn some(word: &str) -> Option<String> {
    Some(word.to_owned())
}

fn preparing(state: &str, version: Option<&str>, why: Option<&str>) -> Option<Preparing> {
    Some(Preparing {
        state: state.into(),
        version: version.map(Into::into),
        why: why.map(Into::into),
        ..Preparing::default()
    })
}

#[test]
fn the_button_goes_from_the_offer_to_the_version_that_runs() {
    let mut status = Status::default();
    let mut show = |seen: Seen, news: News| {
        seen.show(news, &mut status);
        status.clone()
    };
    let fetching = Seen {
        preparing: preparing("fetching", Some("0.2.21"), None),
        ..seen()
    };
    let shown = show(fetching, News::default());
    assert_eq!(shown.here.preparing, some("0.2.21"));
    assert_eq!(shown.button(), None);

    let offers = || Seen {
        offer: some("0.2.21"),
        back: some("0.2.19"),
        ..seen()
    };
    let shown = show(offers(), News::default());
    assert_eq!(shown.button().unwrap().label(), "Update to 0.2.21");
    assert_eq!(shown.stands(), "0.2.21 is ready");
    assert!(shown.offer.unwrap().notes.unwrap().ends_with("0.2.21"));
    assert_eq!(shown.here.back, some("0.2.19"));
    let nightly = Seen {
        nightly: true,
        ..offers()
    };
    let shown = show(nightly, News::default());
    assert_eq!(shown.stands(), "Nightly 0.2.21 is ready");

    // From the press on, before and while the other version starts.
    let pressed = Seen {
        wanted: some("0.2.21"),
        ..offers()
    };
    let coming = Seen {
        coming: some("0.2.21"),
        ..offers()
    };
    for seen in [pressed, coming] {
        let shown = show(seen, News::default());
        assert_eq!(shown.button().unwrap().label(), "Updating to 0.2.21");
        assert_eq!(shown.offer, None);
    }

    // The new one says so as well until everything goes on in it.
    let new = |on_trial| Seen {
        running: "0.2.21".into(),
        wanted: some("0.2.21"),
        back: some("0.2.20"),
        on_trial,
        ..seen()
    };
    let shown = show(new(true), News::default());
    assert_eq!(shown.button().unwrap().label(), "Updating to 0.2.21");
    let news = News {
        updated: some("0.2.20"),
        went_back: None,
    };
    let shown = show(new(false), news);
    assert_eq!(shown.button(), None);
    assert_eq!(shown.updated(), "Updated to 0.2.21");
    // It is said until somebody has heard it.
    let shown = show(new(false), News::default());
    assert_eq!(shown.here.updated, some("0.2.20"));
}

#[test]
fn a_version_that_did_not_work_is_told_until_there_is_another() {
    let mut status = Status::default();
    let news = News {
        updated: None,
        went_back: Some(WentBack {
            version: "0.2.21".into(),
            reason: sentence("it ended unexpectedly"),
        }),
    };
    seen().show(news, &mut status);
    seen().show(News::default(), &mut status);
    let told = status.went_back().unwrap();
    assert!(told.ends_with("It ended unexpectedly."), "{told}");
    let offers = |offer| Seen {
        offer: some(offer),
        ..seen()
    };
    let stays = |seen: Seen| {
        let mut status = status.clone();
        seen.show(News::default(), &mut status);
        status.here.went_back.is_some()
    };
    assert!(stays(offers("0.2.21")));
    assert!(!stays(offers("0.2.22")));
    // Somebody tries the same one again.
    let again = Seen {
        coming: some("0.2.21"),
        ..seen()
    };
    assert!(!stays(again));
}

#[test]
fn what_keeps_a_version_away_is_told_to_those_who_wait_for_it() {
    let shown = |wanted: Option<&str>, state: &str| {
        let mut status = Status::default();
        let seen = Seen {
            wanted: wanted.map(Into::into),
            preparing: preparing(
                state,
                Some("0.2.21"),
                (state == Preparing::FAILED).then_some("It needs more space"),
            ),
            ..seen()
        };
        seen.show(News::default(), &mut status);
        assert_eq!(status.here.preparing, None);
        (
            status.here.trouble.is_some(),
            status.here.updating.is_some(),
        )
    };
    assert_eq!(shown(None, Preparing::OFFLINE), (false, false));
    assert_eq!(shown(Some("0.2.21"), Preparing::OFFLINE), (true, false));
    assert_eq!(shown(None, Preparing::FAILED), (true, false));
    // It runs already.
    assert_eq!(shown(Some("0.2.20"), Preparing::OFFLINE), (false, false));
}

#[test]
fn a_second_update_during_trial_asks_supervisor_to_keep_now() {
    let mut world = World::new().goes_on_as(1);
    world.supervisor().healthy();
    world.network.press("0.2.22", true, false).unwrap();
    let shown = world.step();
    assert_eq!(shown.here.updating, some("0.2.22"));
    assert!(
        world.supervisor().keep_requested(),
        "a wanted newer version during trial must request keep_now instead of stalling 60s"
    );

    // Once keep finishes and selects 0.2.21, wait_until_selected wakes and proceeds.
    let install = world.network.install.clone();
    let tree = world.trees[1].clone();
    let handle = world.network.handle.clone();
    let host = Arc::clone(&world.host);
    let network = Arc::new(Mutex::new(world.network));
    let selector = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        let lock = install.lock().unwrap();
        install.keep(&lock, &tree).unwrap();
        handle.changed().notify();
    });
    let selected = wait_until_selected(&host, &network, &host_handle(&network), &|| false);
    selector.join().unwrap();
    assert_eq!(selected, Ok(true));
}

fn host_handle(network: &Mutex<Network>) -> Handle {
    lock(network).handle.clone()
}

#[test]
fn board_is_seeded_before_clients_are_admitted() {
    let mut world = World::new().goes_on_as(1);
    world.network.seed_board(&world.host);
    let mut shown = Status::default();
    world
        .host
        .services()
        .update_board()
        .change(|status| shown = status.clone());
    // While on trial and not yet healthy, arrived() must wait rather than
    // reporting success from an uninitialized board.
    assert_eq!(shown.here.running, "0.2.21");
    assert_eq!(shown.here.updating, some("0.2.21"));
    assert_eq!(shown.here.back, some("0.2.20"));
    assert_eq!(shown.arrived("0.2.21"), None);

    // A press for the running version while it is still proving follows it.
    let network = Arc::new(Mutex::new(world.network));
    let answer = go_to(&world.host, &network, Some("0.2.21"), false, || false);
    assert_eq!(answer, Ok(some("0.2.21")));
    world.host.services().supervisor().healthy();
    let answer = go_to(&world.host, &network, Some("0.2.21"), false, || false);
    assert_eq!(answer, Ok(None));
}

#[test]
fn board_seed_publishes_rollback_read_only_and_step_persists_without_duplicate() {
    let mut world = World::new();
    world.network.press("0.2.21", false, false).unwrap();
    let bad = world.trees[1].program("cagentsd");
    world.supervisor().replace(bad).unwrap();
    world.supervisor().fails("it ended unexpectedly");
    // Hold the install lock to prove seed_board neither locks nor writes disk.
    let held = world.network.install.lock().unwrap();
    world.network.seed_board(&world.host);
    drop(held);
    assert!(world.state().failed.is_empty());
    assert_eq!(
        world.state().wanted.as_ref().map(|w| w.version.as_str()),
        Some("0.2.21")
    );
    let mut shown = Status::default();
    world
        .host
        .services()
        .update_board()
        .change(|status| shown = status.clone());
    assert_eq!(shown.here.updating, None);
    assert_eq!(
        shown.here.went_back.as_ref().map(|it| it.version.as_str()),
        Some("0.2.21")
    );
    assert!(matches!(shown.arrived("0.2.21"), Some(Err(_))));

    // A window dismisses the notice before the background thread runs step().
    world.host.services().update_board().change(|status| {
        status.seen("0.2.21");
    });
    let after = world.step();
    assert_eq!(world.state().wanted, None);
    assert_eq!(world.state().failed[0].version, "0.2.21");
    assert_eq!(
        after.here.went_back, None,
        "step must persist rollback without re-emitting a dismissed notice"
    );
    assert_eq!(
        after.here.skipped,
        Some(WentBack {
            version: "0.2.21".into(),
            reason: "It ended unexpectedly".into(),
        }),
        "About must keep reporting the skipped version after went_back is dismissed"
    );
    assert_eq!(
        after.stands(),
        "Skipped 0.2.21 — It ended unexpectedly. Waiting for a newer version."
    );
}

#[test]
fn newest_keeps_an_ongoing_try_out_instead_of_resetting_it() {
    let trying = Preparing {
        state: Preparing::TRYING.into(),
        version: some("0.2.21"),
        ..Preparing::default()
    };
    let handle = Handle::preparing_for_test(trying.clone());
    assert_eq!(newest(&handle, None), Ok(some("0.2.21")));
    assert_eq!(handle.preparing(), Some(trying));
}

#[test]
fn repeated_automatic_switch_attempts_across_restarts_stop_and_report_went_back() {
    let mut world = World::new();
    let lock = world.network.install.lock().unwrap();
    world
        .network
        .install
        .set_next(&lock, Some(&world.trees[1]))
        .unwrap();
    drop(lock);
    world.network.press("0.2.21", false, false).unwrap();

    // Simulate three separate daemon runs each trying to switch and losing the
    // supervisor/process before `unfit` is ever recorded.
    for attempt in 1..=MAX_SWITCH_TRIES {
        world.network.counted_try = None;
        let status = world.step();
        assert_eq!(status.here.updating, some("0.2.21"), "attempt {attempt}");
        assert_eq!(world.state().wanted.as_ref().unwrap().tries, attempt);
        assert!(world.supervisor().wanted().is_some());
        world.supervisor().clear_wanted_for_test();
    }

    // Fourth restart sees the persisted cap, stops retrying, refuses permanently,
    // clears wanted and offer immediately, and tells the person how to retry.
    world.network.counted_try = None;
    let status = world.step();
    assert_eq!(world.supervisor().wanted(), None);
    assert_eq!(world.state().wanted, None);
    assert_eq!(status.offer, None);
    assert_eq!(world.state().failed.len(), 1);
    assert_eq!(world.state().failed[0].version, "0.2.21");
    assert_eq!(world.state().failed[0].retry, None);
    assert_eq!(
        status.here.went_back,
        Some(WentBack {
            version: "0.2.21".into(),
            reason: too_many_tries("0.2.21"),
        })
    );
    let reason = &status.here.went_back.as_ref().unwrap().reason;
    assert!(reason.contains("cagents update 0.2.21"));
    assert!(!reason.contains("taking over") && !reason.contains("tries"));

    // Pressing again resets tries so a person can explicitly retry.
    let lock = world.network.install.lock().unwrap();
    world
        .network
        .install
        .set_next(&lock, Some(&world.trees[1]))
        .unwrap();
    drop(lock);
    world.network.press("0.2.21", false, false).unwrap();
    let status = world.step();
    assert_eq!(status.here.updating, some("0.2.21"));
    assert_eq!(world.state().wanted.as_ref().unwrap().tries, 1);
}

#[test]
fn put_offs_and_blocked_preflight_never_count_against_the_try_cap() {
    let mut world = World::new();
    let lock = world.network.install.lock().unwrap();
    world
        .network
        .install
        .set_next(&lock, Some(&world.trees[1]))
        .unwrap();
    drop(lock);
    world.network.press("0.2.21", false, false).unwrap();

    // 1. Mid-warmup put-offs (e.g. an installer grabbed the launch fence while
    //    the replacement warmed up) uncount the try on the next step — even if
    //    intervening step() wakeups ran while `coming.is_some()` and across
    //    simulated daemon restarts.
    for round in 0..6 {
        let status = world.step();
        assert_eq!(status.here.updating, some("0.2.21"), "round {round}");
        assert_eq!(world.state().wanted.as_ref().unwrap().tries, 1);
        assert!(world.supervisor().wanted().is_some());
        // Simulate the wakeup `Line::replace` sends while the replacement is
        // still warming up (`coming.is_some()`).
        let mid = world.step();
        assert_eq!(mid.here.updating, some("0.2.21"), "mid round {round}");
        world.supervisor().is_put_off();
    }
    // Uncount the final put-off without starting another switch (unsupervised
    // preflight blocks before counting).
    world.supervisor().has_no_supervisor();
    world.step();
    assert_eq!(world.state().wanted.as_ref().unwrap().tries, 0);
    assert!(world.state().failed.is_empty());

    // 2. Repeated blocked preflight checks across restarts leave tries at 0.
    for _ in 0..5 {
        world.network.counted_try = None;
        world.step();
        assert_eq!(world.state().wanted.as_ref().unwrap().tries, 0);
    }
    assert!(world.state().failed.is_empty());

    // 3. An excused replacement put off in the same daemon never alters the
    //    persisted try count.
    world.supervisor().is_after(None);
    world.network.counted_try = None;
    let lock = world.network.install.lock().unwrap();
    world
        .network
        .install
        .update_state(&lock, |state| {
            state.wanted.as_mut().unwrap().tries = MAX_SWITCH_TRIES;
        })
        .unwrap();
    drop(lock);
    world
        .supervisor()
        .is_excused_for_test(world.trees[1].program("cagentsd"));
    let status = world.step();
    assert_eq!(status.here.updating, some("0.2.21"));
    assert_eq!(
        world.state().wanted.as_ref().unwrap().tries,
        MAX_SWITCH_TRIES
    );
    world.supervisor().is_put_off();
    world.supervisor().has_no_supervisor();
    world.step();
    assert_eq!(
        world.state().wanted.as_ref().unwrap().tries,
        MAX_SWITCH_TRIES
    );
    assert!(world.state().failed.is_empty());
}

#[test]
fn skipped_tracks_newest_permanent_failure_until_newer_offer_or_install() {
    let mut world = World::new();
    world.network.ask_of = nobody;
    {
        let install = &world.network.install;
        let lock = install.lock().unwrap();
        install.set_next(&lock, None).unwrap();
        // A temporary pause (retry.is_some()) is not permanently skipped.
        install
            .refuse(
                &lock,
                &world.trees[2],
                "it needs more space",
                Some(Duration::from_secs(600)),
            )
            .unwrap();
        // A permanent failure for a newer version populates skipped.
        install
            .refuse(&lock, &world.trees[1], "it ended (signal: 11)", None)
            .unwrap();
        // An equal/older version failure is ignored.
        install
            .refuse(&lock, &world.trees[0], "old failure", None)
            .unwrap();
    }
    let shown = world.step();
    assert_eq!(
        shown.here.skipped,
        Some(WentBack {
            version: "0.2.21".into(),
            reason: "It ended (signal: 11)".into(),
        })
    );
    assert_eq!(
        shown.stands(),
        "Skipped 0.2.21 — It ended (signal: 11). Waiting for a newer version."
    );

    // Offering a newer version clears skipped automatically.
    {
        let install = &world.network.install;
        let lock = install.lock().unwrap();
        install.set_next(&lock, Some(&world.trees[2])).unwrap();
    }
    let shown = world.step();
    assert_eq!(
        shown.offer.as_ref().map(|o| o.version.as_str()),
        Some("0.2.22")
    );
    assert_eq!(shown.here.skipped, None);
    // Everybody is still offered 0.2.21.
    assert_eq!(shown.stands(), "Nightly 0.2.22 is ready");

    // Installing/running a newer version also clears skipped.
    let mut world = world.goes_on_as(2);
    world.supervisor().healthy();
    let shown = world.step();
    assert_eq!(shown.here.skipped, None);
    assert_eq!(shown.stands(), "Up to date");
}

#[test]
fn offline_before_any_successful_check_reports_offline_instead_of_up_to_date() {
    use crate::update::face::OFFLINE_SINCE_START;

    // Never checked yet: OFFLINE with no wanted version sets here.offline (calm, non-destructive).
    let mut status = Status::default();
    Seen {
        preparing: preparing(Preparing::OFFLINE, None, None),
        checked: false,
        ..seen()
    }
    .show(News::default(), &mut status);
    assert!(status.here.offline);
    assert_eq!(status.here.trouble, None);
    assert_eq!(status.stands(), OFFLINE_SINCE_START);
    assert!(!status.has_trouble());

    // While looking for a newer version without a known version yet, report checking.
    Seen {
        preparing: preparing(Preparing::LOOKING, None, None),
        checked: false,
        ..seen()
    }
    .show(News::default(), &mut status);
    assert!(status.here.checking);
    assert!(!status.here.offline);
    assert_eq!(status.here.trouble, None);
    assert_eq!(status.stands(), "Checking for updates…");
    assert!(!status.has_trouble());

    // End-to-end through Network::step with checked = None and with a failed-only Checked.
    let mut world = World::new();
    {
        let install = &world.network.install;
        let lock = install.lock().unwrap();
        install.set_next(&lock, None).unwrap();
        install
            .update_state(&lock, |state| state.checked = None)
            .unwrap();
    }
    world.network.handle = Handle::preparing_for_test(Preparing {
        state: Preparing::OFFLINE.into(),
        ..Preparing::default()
    });
    let shown = world.step();
    assert!(shown.here.offline);
    assert_eq!(shown.here.trouble, None);
    assert_eq!(shown.stands(), OFFLINE_SINCE_START);

    // After a first failed check persisted error-only Checked (no prior version).
    {
        let install = &world.network.install;
        let lock = install.lock().unwrap();
        install
            .update_state(&lock, |state| {
                state.checked = Some(Checked {
                    at: 1,
                    version: None,
                    error: Some("offline".into()),
                });
            })
            .unwrap();
    }
    let shown = world.step();
    assert!(shown.here.offline);
    assert_eq!(shown.here.trouble, None);
    assert_eq!(shown.stands(), OFFLINE_SINCE_START);

    // Once a check has succeeded previously, transient offline stays quiet when nothing is wanted.
    world.offers(Some("0.2.20"));
    let shown = world.step();
    assert!(!shown.here.offline);
    assert_eq!(shown.here.trouble, None);
    assert_eq!(shown.stands(), "Up to date");
}
