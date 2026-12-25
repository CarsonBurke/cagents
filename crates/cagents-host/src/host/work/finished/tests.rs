use super::*;
use crate::work::{Activity, ActivitySource, Forge, Head, Project, Worktree};

const MANAGED: &str = ".worktrees";

/// A board with one landed worktree, `.worktrees/a`, last touched exactly
/// [`UNTOUCHED`] before the time returned with it.
fn board(root: &Path) -> (Board, SystemTime) {
    let path = root.join(".worktrees/a");
    std::fs::create_dir_all(&path).unwrap();
    let now = SystemTime::UNIX_EPOCH + 10 * UNTOUCHED;
    let touched = u64::try_from((9 * UNTOUCHED).as_millis()).unwrap();
    let item = Item {
        project: root.join(".git"),
        project_name: "repo".into(),
        key: ItemKey::Branch("a".into()),
        branch: Some("a".into()),
        worktree: Some(Worktree {
            path,
            primary: false,
            locked: false,
            created_at_unix_ms: Some(touched),
        }),
        head: Some(Head {
            oid: "1".repeat(40),
            committed_at_unix_ms: Some(touched),
        }),
        comparison: None,
        dirty: None,
        pull_request: None,
        linear: None,
        sessions: Vec::new(),
        last_activity: Some(Activity {
            at_unix_ms: touched,
            source: ActivitySource::Commit,
        }),
        error: None,
        column: Column::Landed,
        derived: Column::Landed,
        pinned: false,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    };
    let project = Project {
        repository: root.join(".git"),
        name: "repo".into(),
        root: Some(root.to_owned()),
        base: Some("origin/main".into()),
        scanned_at_unix_ms: Some(touched),
        scan_error: None,
        forge: Forge::Pending,
    };
    let board = Board {
        generated_at_unix_ms: touched,
        stale_after_days: 14,
        projects: vec![project],
        items: vec![item],
        linear_unavailable: None,
    };
    (board, now)
}

#[test]
fn only_a_landed_worktree_nobody_touched_for_a_day_is_finished() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (board, now) = board(&root);
    let path = |board: &Board, now| finished(board, &board.items[0], MANAGED, now);
    let lately = Err(Some("it or its pull request changed within the last day"));
    assert_eq!(path(&board, now), Ok(root.join(".worktrees/a")));
    assert_eq!(path(&board, now - Duration::from_millis(1)), lately);

    let stays = |why: Option<&'static str>, change: &dyn Fn(&mut Board)| {
        let mut board = board.clone();
        change(&mut board);
        assert_eq!(path(&board, now), Err(why));
    };
    fn worktree(board: &mut Board) -> &mut Worktree {
        board.items[0].worktree.as_mut().unwrap()
    }
    // Nobody expects these to go, so nothing is said of them.
    stays(None, &|board| board.items[0].derived = Column::InReview);
    stays(None, &|board| worktree(board).primary = true);
    stays(None, &|board| board.items[0].worktree = None);

    let unread = Some("Git couldn't read it or its project");
    stays(unread, &|board| board.items[0].error = Some("no".into()));
    stays(unread, &|board| {
        board.projects[0].scan_error = Some("no".into());
    });
    // A pin moves a card, and says that a person has plans for it.
    stays(Some("you pinned its card on the Work board"), &|board| {
        board.items[0].pinned = true;
        board.items[0].column = Column::Active;
    });
    stays(Some("its project is no longer open"), &|board| {
        board.projects.clear();
    });
    stays(Some("it is locked"), &|board| worktree(board).locked = true);
    stays(Some("no branch is checked out in it"), &|board| {
        board.items[0].branch = None;
    });
    stays(
        Some("its branch is checked out in another worktree too"),
        &|board| board.items[0].key = ItemKey::Worktree(root.join(".worktrees/a")),
    );
    stays(Some("the default branch is checked out in it"), &|board| {
        board.items[0].branch = Some("main".into());
    });
    stays(Some("nothing says when it was last touched"), &|board| {
        board.items[0].last_activity = None;
    });
    // Made for a branch merged long ago.
    stays(lately.unwrap_err(), &|board| {
        *worktree(board).created_at_unix_ms.as_mut().unwrap() += 1;
    });
    stays(Some("its folder can't be opened"), &|board| {
        worktree(board).path = root.join(".worktrees/gone");
    });
}

#[test]
fn a_worktree_somewhere_else_is_never_finished() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (mut board, now) = board(&root);
    let mut finished_at = |path: PathBuf| {
        board.items[0].worktree.as_mut().unwrap().path = path;
        finished(&board, &board.items[0], MANAGED, now)
    };
    let outside = Err(Some("it is outside the project's folder for worktrees"));
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    assert_eq!(finished_at(elsewhere.clone()), outside);
    assert_eq!(finished_at(root.join(".worktrees")), outside);
    assert_eq!(
        finished_at(root.join(".worktrees/a/../../elsewhere")),
        outside
    );
    // Nor through a link that lies in the directory.
    let link = root.join(".worktrees/link");
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    assert_eq!(finished_at(link), outside);
}

#[test]
fn a_look_says_of_each_landed_worktree_why_it_stays() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (mut board, now) = board(&root);
    let mut add = |name: &str, change: &dyn Fn(&mut Item)| {
        let mut item = board.items[0].clone();
        item.key = ItemKey::Branch(name.into());
        item.branch = Some(name.into());
        let path = root.join(".worktrees").join(name);
        std::fs::create_dir(&path).unwrap();
        item.worktree.as_mut().unwrap().path = path;
        change(&mut item);
        board.items.push(item);
    };
    add("pinned", &|item| item.pinned = true);
    add("open", &|item| item.derived = Column::InReview);
    add("held", &|_| ());
    let held = &board.items[3];
    let holds = Stays::Lasting("it holds ignored files: .env".into());
    let rest = Rest::after(&holds, facts(held), None, SystemTime::now());
    let mut stayed = Stayed::from([(root.join(".worktrees/held"), rest)]);

    let last = LastLook::default();
    let said = || {
        let left = last.left()?;
        Some(
            left.into_iter()
                .map(|staying| (staying.item, staying.reason))
                .collect::<Vec<_>>(),
        )
    };
    let line = |item: &str, reason: Option<&str>| (item.to_owned(), reason.map(str::to_owned));
    assert_eq!(said(), None);
    let pinned = line("pinned", Some("you pinned its card on the Work board"));
    let ignored = line("held", Some("it holds ignored files: .env"));
    last.begins(left(&board, MANAGED, now, &stayed));
    assert_eq!(
        said(),
        Some(vec![line("a", None), pinned.clone(), ignored.clone()])
    );

    last.stays(&board.items[0], "a pane opens in it");
    std::fs::remove_dir(root.join(".worktrees/held")).unwrap();
    assert_eq!(
        said(),
        Some(vec![line("a", Some("a pane opens in it")), pinned])
    );

    // What was found before the worktree changed no longer counts.
    std::fs::create_dir(root.join(".worktrees/held")).unwrap();
    for rest in stayed.values_mut() {
        rest.facts.1 = None;
    }
    last.begins(left(&board, MANAGED, now, &stayed));
    assert_eq!(said().unwrap()[2], line("held", None));
    last.forget();
    assert_eq!(said(), None);
}

/// A look as the daemon takes it, having found nothing before.
#[cfg(target_os = "linux")]
pub(in crate::host::work) fn look(host: &SharedHost) -> Result<(), String> {
    let inner = Inner {
        host: Arc::downgrade(host),
        wake: Wake::default(),
    };
    inner.look(host, &mut Stayed::new())
}

#[test]
fn a_reason_leaves_out_advice_for_somebody_who_just_asked() {
    for (reason, said) in [
        (
            "Cagents is still checking an agent in this worktree. Try again in a moment.",
            "Cagents is still checking an agent in this worktree",
        ),
        (
            "An automation run in this worktree hasn't finished. Finish or cancel it in Automations, then try again.",
            "An automation run in this worktree hasn't finished",
        ),
        (
            "vim (process 7) is using this worktree; close it and retry",
            "vim (process 7) is using this worktree",
        ),
        (
            "Nothing was deleted. A cagents window hasn't finished protecting the folders it shows. Try again in half a minute. If that doesn't help, close your cagents windows.",
            "A cagents window hasn't finished protecting the folders it shows",
        ),
        (
            "This worktree is locked: on a stick. Unlock it with git worktree unlock first. What it held is also saved in refs/a",
            "This worktree is locked: on a stick. What it held is also saved in refs/a",
        ),
        (
            crate::terminal_ipc::DAEMON_BUSY,
            "The daemon is finishing another operation",
        ),
        (removal::CHANGED, "it changed while it was being checked"),
        (
            "it holds ignored files: a.txt; b. c",
            "it holds ignored files: a.txt; b. c",
        ),
        ("Try again.", "Try again."),
    ] {
        let stays = Stays::Passing(reason.into());
        let rest = Rest::after(&stays, (None, None), None, SystemTime::now());
        assert_eq!(rest.reason, said);
    }
}

/// Whatever kept it is said until it is read again, also once its rest is
/// over and while others are read first.
#[test]
fn a_resting_worktree_keeps_its_last_reason() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (board, now) = board(&root);
    let facts = facts(&board.items[0]);
    for (stays, reason) in [
        (
            Stays::Until(HOUR),
            "something in it changed within the last day",
        ),
        (Stays::Lasting("it holds files".into()), "it holds files"),
        (Stays::Passing("a pane is open".into()), "a pane is open"),
    ] {
        let rest = Rest::after(&stays, facts.clone(), None, now);
        assert!(rest.lasts(&facts, now));
        let over = now + rest.length;
        assert!(!rest.lasts(&facts, over));
        let stayed = Stayed::from([(root.join(".worktrees/a"), rest)]);
        for time in [now, over] {
            let left = left(&board, MANAGED, time, &stayed);
            assert_eq!(left[0].1.reason.as_deref(), Some(reason));
        }
    }
}

/// A worktree with a file deep in it and Git's directory for it, both made
/// two days before `now`.
struct Idle {
    _root: tempfile::TempDir,
    worktree: PathBuf,
    admin: PathBuf,
    now: SystemTime,
}

const HOUR: Duration = Duration::from_secs(60 * 60);

impl Idle {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let (worktree, admin) = (root.path().join("worktree"), root.path().join("admin"));
        fs::create_dir_all(worktree.join("build/deep")).unwrap();
        fs::write(worktree.join("build/deep/output"), "x").unwrap();
        fs::create_dir_all(admin.join("logs")).unwrap();
        for name in ["HEAD", "index", "COMMIT_EDITMSG"] {
            fs::write(admin.join(name), "x").unwrap();
        }
        // Nobody can set a change time, so the clock goes ahead instead. A log
        // holds whole seconds.
        let made = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(made) + 2 * UNTOUCHED;
        let idle = Self {
            _root: root,
            worktree,
            admin,
            now,
        };
        idle.log(2 * UNTOUCHED);
        idle
    }

    fn quiet(&self) -> Result<Survey, Stays> {
        quiet(
            &self.worktree,
            &self.admin,
            self.now,
            &CancellationToken::new(),
        )
    }

    fn change(&self, path: &Path, age: Duration) {
        let file = fs::File::open(path).unwrap();
        file.set_modified(self.now - age).unwrap();
    }

    /// Writes a log whose last entry has this age.
    fn log(&self, age: Duration) {
        let time = (self.now - age)
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let oid = "1".repeat(40);
        fs::write(
            self.admin.join("logs/HEAD"),
            format!(
                "{oid} {oid} A B <a@example.invalid> 1 +0000\tcommit: first\n\
                 {oid} {oid} A B <a@example.invalid> {time} -0700\tcommit: a > 5 b\n"
            ),
        )
        .unwrap();
    }
}

#[test]
fn a_file_changed_deep_down_keeps_it() {
    let idle = Idle::new();
    idle.quiet().unwrap();
    for path in ["build/deep/output", "build/deep", ""] {
        let path = idle.worktree.join(path);
        idle.change(&path, HOUR);
        assert_eq!(
            idle.quiet().unwrap_err(),
            Stays::Until(UNTOUCHED - HOUR),
            "{}",
            path.display()
        );
        idle.change(&path, UNTOUCHED);
        idle.quiet().unwrap();
    }
    // A time to come was made up, and the change time tells when.
    let file = idle.worktree.join("build/deep/output");
    fs::File::open(&file)
        .unwrap()
        .set_modified(idle.now + HOUR)
        .unwrap();
    idle.quiet().unwrap();
    // It can't for a file that has a link elsewhere.
    fs::hard_link(&file, idle.admin.join("link")).unwrap();
    assert_eq!(idle.quiet().unwrap_err(), Stays::Until(UNTOUCHED));
    fs::remove_dir_all(&idle.worktree).unwrap();
    assert!(matches!(idle.quiet(), Err(Stays::Lasting(_))));
}

#[test]
fn a_commit_or_staging_lately_keeps_it() {
    let idle = Idle::new();
    for name in ["HEAD", "index", "COMMIT_EDITMSG"] {
        let path = idle.admin.join(name);
        idle.change(&path, HOUR);
        assert_eq!(
            idle.quiet().unwrap_err(),
            Stays::Until(UNTOUCHED - HOUR),
            "{name}"
        );
        idle.change(&path, UNTOUCHED);
        idle.quiet().unwrap();
    }
    idle.log(HOUR);
    assert_eq!(idle.quiet().unwrap_err(), Stays::Until(UNTOUCHED - HOUR));
    let log = idle.admin.join("logs/HEAD");
    fs::write(&log, "no entry").unwrap();
    assert!(matches!(idle.quiet(), Err(Stays::Lasting(_))));
    // Git empties a log whose entries have all expired.
    fs::write(&log, "").unwrap();
    idle.quiet().unwrap();
    // It keeps none where `core.logAllRefUpdates` is off.
    fs::remove_file(&log).unwrap();
    idle.quiet().unwrap();
    fs::remove_file(idle.admin.join("HEAD")).unwrap();
    assert!(matches!(idle.quiet(), Err(Stays::Lasting(_))));
}

#[test]
fn gc_rewriting_the_log_is_no_activity() {
    let idle = Idle::new();
    // It writes the same entries anew.
    idle.change(&idle.admin.join("logs/HEAD"), Duration::ZERO);
    idle.quiet().unwrap();
}

#[test]
fn a_worktree_changed_lately_is_not_read_again_until_its_day_is_up() {
    let now = SystemTime::now();
    let rest = |left| Rest::after(&Stays::Until(left), (None, None), None, now).length;
    assert_eq!(rest(UNTOUCHED - HOUR), UNTOUCHED - HOUR);
    assert_eq!(rest(Duration::ZERO), USED);
    assert_eq!(rest(2 * UNTOUCHED), UNTOUCHED);

    // It says nothing about how long the next reason lasts.
    let changed = Rest::after(&Stays::Until(20 * HOUR), (None, None), None, now);
    let clash = Stays::Lasting("another Git operation is running".into());
    let after = Rest::after(&clash, (None, None), Some(&changed), now);
    assert_eq!(after.length, STAYS);
    // A clock set back doesn't draw a rest out.
    assert!(changed.lasts(&(None, None), now + 19 * HOUR));
    assert!(!changed.lasts(&(None, None), now - HOUR));
}

#[test]
fn a_worktree_that_holds_work_is_read_ever_less_often() {
    let facts = |oid: &str| (Some(oid.to_owned()), Some(1));
    let now = SystemTime::now();
    let holds = Stays::Lasting("it holds ignored files".into());
    let after = |stays: &Stays, oid: &str, before: Option<&Rest>| {
        Rest::after(stays, facts(oid), before, now)
    };

    let first = after(&holds, "a", None);
    assert!(first.lasts(&facts("a"), now + STAYS - Duration::from_secs(1)));
    assert!(!first.lasts(&facts("a"), now + STAYS));
    // A new commit is looked at right away.
    assert!(!first.lasts(&facts("b"), now));

    let second = after(&holds, "a", Some(&first));
    assert_eq!(second.length, 2 * STAYS);
    let third = after(&holds, "a", Some(&second));
    let fourth = after(&holds, "a", Some(&third));
    assert_eq!(after(&holds, "a", Some(&fourth)).length, STAYS_LONGEST);
    assert_eq!(after(&holds, "b", Some(&fourth)).length, STAYS);

    let busy = after(&"a pane opens in it".into(), "a", Some(&fourth));
    assert_eq!(busy.length, USED);
    assert_eq!(after(&holds, "a", Some(&busy)).length, STAYS);
}

#[test]
fn a_look_is_skipped_after_a_refused_stop_and_never_begins_once_stopped() {
    let host = crate::host::worktree_removal::tests::host();
    let inner = Inner {
        host: Arc::downgrade(&host),
        wake: Wake::default(),
    };
    let look = inner.begin(&host).unwrap();
    host.unattended_removals().cancel();
    assert!(look.is_cancelled());
    assert!(inner.begin(&host).is_none());
    assert!(!inner.begin(&host).unwrap().is_cancelled());
    inner.wake.stop();
    assert!(inner.begin(&host).is_none());
}
