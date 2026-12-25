//! A window on another computer hears of changes to the files here without
//! asking again and again, and has this computer search them.
use super::{
    worktree_creation::{connect, git, isolated},
    *,
};
use crate::{
    control::{ControlClient, ControlError},
    file_search::{self, text},
    file_watch::{self, Observed, Target, Watched},
};

/// Long before a request with nothing to say is answered.
const SOON: Duration = Duration::from_secs(60);

/// Asks what is known of `targets` until each is watched or can't be, as a
/// window does: a checkout's folders take a moment to find.
fn watch(client: &mut ControlClient, targets: Vec<Watched>) -> Vec<Observed> {
    let mut asked = file_watch::Request {
        targets,
        hold_seconds: file_watch::HOLD.as_secs(),
    };
    loop {
        let reply = client
            .watch_files(asked.encode().unwrap(), SOON)
            .unwrap()
            .expect("this daemon watches files for a window");
        let reply = file_watch::Reply::decode(&reply).unwrap();
        assert_eq!(reply.observed.len(), asked.targets.len());
        if !reply.observed.contains(&Observed::Waiting) {
            return reply.observed;
        }
        for (target, seen) in asked.targets.iter_mut().zip(reply.observed) {
            target.seen = Some(seen);
        }
    }
}

fn unseen(target: Target) -> Watched {
    Watched { target, seen: None }
}

/// Asks what is known of `target`, then again while `change` is made, and
/// returns both answers.
fn before_and_after(
    client: &mut ControlClient,
    target: Target,
    change: impl FnOnce() + Send,
) -> (Observed, Observed) {
    let before = watch(client, vec![unseen(target.clone())]).remove(0);
    assert!(matches!(before, Observed::At(_)), "{before:?}");
    let seen = Some(before.clone());
    let after = std::thread::scope(|scope| {
        scope.spawn(change);
        watch(client, vec![Watched { target, seen }]).remove(0)
    });
    (before, after)
}

#[test]
fn a_window_hears_of_a_file_a_folder_and_a_checkout() {
    isolated(|window| {
        let root = window.root.clone();
        let file = root.join("notes.md");
        std::fs::write(&file, "one\n").unwrap();
        let (before, after) =
            before_and_after(&mut window.client, Target::File(file.clone()), || {
                std::fs::write(&file, "one and two\n").unwrap();
            });
        assert_ne!(before, after);

        // A change made while no request is held is told at once.
        std::fs::remove_file(&file).unwrap();
        let gone = watch(
            &mut window.client,
            vec![Watched {
                target: Target::File(file.clone()),
                seen: Some(after.clone()),
            }],
        );
        assert_ne!(gone, [after]);

        let folder = root.join("docs");
        std::fs::create_dir(&folder).unwrap();
        let (before, after) =
            before_and_after(&mut window.client, Target::Folder(folder.clone()), || {
                std::fs::write(folder.join("new.md"), "").unwrap();
            });
        assert_ne!(before, after);

        let (before, after) =
            before_and_after(&mut window.client, Target::Checkout(root.clone()), || {
                git(&root, &["commit", "-q", "--allow-empty", "-m", "later"]);
            });
        assert_ne!(before, after);
        // A second window joins the watch and is told the same.
        let (mut second, server) = connect(&window.host, 4);
        let joined = watch(&mut second, vec![unseen(Target::Checkout(root))]);
        assert!(matches!(joined[..], [Observed::At(_)]), "{joined:?}");
        drop(second);
        server.join().unwrap();
    });
}

#[test]
fn a_folder_that_is_no_checkout_says_so_beside_what_is_watched() {
    isolated(|window| {
        let plain = tempfile::tempdir().unwrap();
        let told = watch(
            &mut window.client,
            vec![
                unseen(Target::Checkout(plain.path().into())),
                unseen(Target::Folder(plain.path().into())),
            ],
        );
        assert!(
            matches!(told[..], [Observed::Unwatched(_), Observed::At(_)]),
            "{told:?}"
        );
    });
}

#[test]
fn a_window_that_leaves_ends_the_request_it_held() {
    isolated(|window| {
        let target = Target::Folder(window.root.clone());
        let (mut client, server) = connect(&window.host, 4);
        let seen = Some(watch(&mut client, vec![unseen(target.clone())]).remove(0));
        let request = file_watch::Request {
            targets: vec![Watched { target, seen }],
            hold_seconds: file_watch::HOLD.as_secs(),
        };
        // Gives up on its own, as a window does that no longer shows it.
        let given_up = client.watch_files(request.encode().unwrap(), Duration::from_millis(200));
        assert!(given_up.is_err(), "{given_up:?}");
        drop(client);
        let left = Instant::now();
        server.join().unwrap();
        assert!(left.elapsed() < SOON, "the request was held on");
    });
}

fn search(
    client: &mut ControlClient,
    request: &file_search::Request,
) -> Result<file_search::Reply, ControlError> {
    let reply = client
        .search_files(request.encode().unwrap(), SOON)?
        .expect("this daemon searches files for a window");
    Ok(file_search::Reply::decode(&reply).unwrap())
}

#[test]
fn a_window_searches_the_names_of_files_here() {
    isolated(|window| {
        let root = window.root.clone();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/plan.rs"), "// TODO later\n").unwrap();
        let names = search(
            &mut window.client,
            &file_search::Request::Names {
                root: root.clone(),
                query: "PLAN".into(),
                limit: 10,
            },
        )
        .unwrap();
        let file_search::Reply::Names(found) = names;
        assert_eq!(found.paths, [Path::new("src/plan.rs")]);
        // A folder that can't be named is the window's to correct.
        let relative = file_search::Request::Names {
            root: "src".into(),
            query: "plan".into(),
            limit: 10,
        };
        assert!(search(&mut window.client, &relative).is_err());
    });
}

fn search_text(
    client: &mut ControlClient,
    request: &text::remote::Request,
) -> Result<text::remote::Reply, ControlError> {
    let reply = client
        .search_text(request.encode().unwrap(), SOON)?
        .expect("this daemon searches the text of files for a window");
    Ok(text::remote::Reply::decode(&reply).unwrap())
}

#[test]
fn a_window_searches_the_text_of_files_here() {
    isolated(|window| {
        let root = window.root.clone();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/later.rs"), "one\n// tide later\n").unwrap();
        std::fs::write(root.join("src/open.rs"), "// tide\n").unwrap();
        let mut request = text::remote::Request {
            root,
            query: "TIDE".into(),
            options: text::Options::default(),
            held: vec!["src/open.rs".into()],
        };
        let reply = search_text(&mut window.client, &request).unwrap();
        let [found] = &reply.matches[..] else {
            panic!("one file is read here: {reply:?}");
        };
        assert_eq!(found.path, Path::new("src/later.rs"));
        assert_eq!((found.line, found.range.clone()), (1, 3..7));
        // The window holds the other's text, and is told where it belongs.
        let held = text::remote::Held { file: 0, before: 1 };
        assert_eq!(reply.held, [held]);

        // What can't be searched for is said, and the connection still serves.
        request.options.find.regex = true;
        request.query = "(".into();
        let refused = search_text(&mut window.client, &request);
        assert!(
            matches!(
                refused,
                Err(ControlError::Remote {
                    code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
                    ..
                })
            ),
            "{refused:?}"
        );
        request.query = "tide$".into();
        assert!(search_text(&mut window.client, &request).is_ok());
    });
}
