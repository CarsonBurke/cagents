use super::*;
use crate::agent::Provider;
use crate::model::TerminalId;
use serde_json::json;
use std::path::Path;

/// A Claude account under `root` keeping `count` conversations in
/// `project`, each asking `prompt` and its number.
fn claude(root: &Path, project: &Path, count: usize, prompt: &str) -> crate::chat::Launch {
    let home = root.join("claude");
    std::fs::create_dir_all(&home).unwrap();
    let account = crate::account::Account {
        provider: Provider::Claude,
        home: crate::account::AccountHome::Linked {
            key: uuid::Uuid::new_v4(),
            path: home,
        },
    };
    let seed = crate::chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.into(),
        &account,
    )
    .unwrap();
    let directory = Provider::Claude
        .session_root(&seed.launch.recipe)
        .unwrap()
        .join("projects/project");
    std::fs::create_dir_all(&directory).unwrap();
    for number in 0..count {
        let id = uuid::Uuid::new_v4();
        let record = json!({
            "type": "user",
            "sessionId": id,
            "cwd": project,
            "message": {"content": format!("{prompt} {number}")},
        });
        std::fs::write(directory.join(format!("{id}.jsonl")), format!("{record}\n")).unwrap();
    }
    seed.launch
}

/// Held by a test that opens listings, which share the daemon's few.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn ask(request: &Request) -> Result<Reply, String> {
    let reply = execute(&serde_json::to_string(request).unwrap(), None, |_| Ok(()))?;
    Ok(serde_json::from_str(&reply).unwrap())
}

#[test]
fn checking_one_transcript_distinguishes_removal_from_a_dangling_link() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("transcript.jsonl");
    let request = Request::TranscriptMissing { path: path.clone() };
    std::fs::write(&path, "saved record").unwrap();
    assert!(matches!(
        ask(&request).unwrap(),
        Reply::TranscriptMissing(false)
    ));
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        ask(&request).unwrap(),
        Reply::TranscriptMissing(true)
    ));
    std::os::unix::fs::symlink("absent.jsonl", &path).unwrap();
    assert!(matches!(
        ask(&request).unwrap(),
        Reply::TranscriptMissing(false)
    ));
}

fn open(seeds: Vec<crate::chat::Launch>, check: Vec<PathBuf>) -> (String, usize, Vec<PathBuf>) {
    match ask(&Request::Open {
        seeds,
        check,
        resolve: Vec::new(),
    })
    .unwrap()
    {
        Reply::Opened {
            listing,
            total,
            missing,
            ..
        } => (listing, total, missing),
        reply => panic!("not opened: {reply:?}"),
    }
}

/// A window asks what the folders its picker looks in resolve to here, and is
/// told once of each that resolves elsewhere.
#[test]
fn a_device_resolves_the_folders_a_picker_looks_in() {
    let _serial = serial();
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().canonicalize().unwrap().join("real");
    let link = real.with_file_name("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let request = Request::Open {
        seeds: Vec::new(),
        check: Vec::new(),
        resolve: vec![link.clone(), real.clone(), link.clone(), real.join("gone")],
    };
    let Reply::Opened { resolved, .. } = ask(&request).unwrap() else {
        panic!("not opened");
    };
    assert_eq!(resolved, [(link, real)]);
}

fn read(listing: &str, from: usize, limit: usize) -> Result<crate::Page, String> {
    match ask(&Request::Read {
        listing: listing.into(),
        from,
        limit,
    })? {
        Reply::Read(page) => Ok(page),
        reply => panic!("not read: {reply:?}"),
    }
}

#[test]
fn a_device_lists_its_conversations_page_by_page_as_a_window_would() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let seed = claude(root.path(), &project, 5, "Fix the build");
    let gone = root.path().join("gone");
    let (listing, total, missing) = open(vec![seed.clone()], vec![project.clone(), gone.clone()]);
    assert_eq!(total, 5);
    assert_eq!(missing, vec![gone]);

    let mut remote = Vec::new();
    let mut from = 0;
    while from < total {
        let page = read(&listing, from, 2).unwrap();
        assert!(page.read > from && page.read <= from + 2);
        from = page.read;
        remote.extend(page.conversations);
    }

    // The window reading this computer lists the same rows.
    let cancel = AtomicBool::new(false);
    let (mut local, _) = Listing::open(vec![seed], Default::default(), None, &[], &cancel);
    let local = local.read(0, total, None, &cancel).conversations;
    let rows = |found: &[crate::Found]| {
        found
            .iter()
            .map(|found| {
                (
                    found.id().to_owned(),
                    found.title.clone(),
                    found.directory().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(&remote), rows(&local));
    assert_eq!(remote.len(), 5);
    assert!(
        remote
            .iter()
            .all(|found| found.title.starts_with("Fix the build"))
    );

    assert!(matches!(
        ask(&Request::Close {
            listing: listing.clone()
        }),
        Ok(Reply::Closed)
    ));
    // A closed listing, or one a restarted daemon never opened, says so
    // rather than reading as empty.
    assert_eq!(read(&listing, 0, 2).unwrap_err(), wire::EXPIRED);
    assert_eq!(read("unknown", 0, 2).unwrap_err(), wire::EXPIRED);
}

#[test]
fn a_page_stays_within_its_byte_budget_yet_always_moves_on() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let long = "x".repeat(4096);
    let seed = claude(root.path(), &project, 4, &long);
    let cancel = AtomicBool::new(false);
    let (mut listing, _) = Listing::open(vec![seed], Default::default(), None, &[], &cancel);
    // Smaller than any one conversation: each page still sends one.
    let page = listing.read(0, 4, Some(16), &cancel);
    assert_eq!((page.conversations.len(), page.read), (1, 1));
    let page = listing.read(1, 4, Some(usize::MAX), &cancel);
    assert_eq!((page.conversations.len(), page.read), (3, 4));
    // A cancelled read sends nothing and stays where it was.
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let page = listing.read(0, 4, None, &cancel);
    assert_eq!((page.conversations.len(), page.read), (0, 0));
}

#[test]
fn a_refused_or_unreadable_request_reads_nothing() {
    let request = serde_json::to_string(&Request::Open {
        seeds: Vec::new(),
        check: Vec::new(),
        resolve: Vec::new(),
    })
    .unwrap();
    assert_eq!(
        execute(&request, None, |_| Err::<(), _>("refused".into())).unwrap_err(),
        "refused"
    );
    assert!(execute("{", None, |_| -> Result<(), String> { panic!("admitted") }).is_err());
    // A newer window's field this daemon doesn't know is no error.
    let newer = json!({"Open": {"seeds": [], "check": [], "resolve": [], "later": 1}});
    let _serial = serial();
    assert!(execute(&newer.to_string(), None, |_| Ok(())).is_ok());
}

#[test]
fn the_daemon_keeps_only_a_few_listings() {
    let _serial = serial();
    let ids = (0..LISTINGS + 1)
        .map(|_| open(Vec::new(), Vec::new()).0)
        .collect::<Vec<_>>();
    assert!(read(&ids[LISTINGS], 0, 1).is_ok());
    assert_eq!(read(&ids[0], 0, 1).unwrap_err(), wire::EXPIRED);
}

#[test]
fn the_daemon_lets_the_cache_go_with_its_last_listing() {
    let _serial = serial();
    let ids = (0..LISTINGS)
        .map(|_| open(Vec::new(), Vec::new()).0)
        .collect::<Vec<_>>();
    let shared = Arc::downgrade(&cache());
    assert!(shared.upgrade().is_some());
    for listing in ids {
        assert!(matches!(
            ask(&Request::Close { listing }),
            Ok(Reply::Closed)
        ));
    }
    assert!(shared.upgrade().is_none());
}

#[test]
fn an_agent_not_asked_again_still_says_which_folders_are_gone() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("gone");
    let account = crate::account::Account::system(Provider::Antigravity);
    let request = Request::Agent {
        account: account.clone(),
        home: None,
        list: false,
        known: vec![
            ("kept".into(), root.path().to_owned()),
            ("lost".into(), gone.clone()),
        ],
    };
    let mut admitted = None;
    let reply = execute(&serde_json::to_string(&request).unwrap(), None, |asked| {
        admitted = asked.cloned();
        Ok(())
    })
    .unwrap();
    // The account is admitted, as an account operation waits for.
    assert_eq!(admitted.map(|it| it.id()), Some(account.id()));
    match serde_json::from_str(&reply).unwrap() {
        Reply::Agent {
            listed, missing, ..
        } => {
            assert!(listed.is_none());
            assert_eq!(missing, vec![gone]);
        }
        reply => panic!("not an agent's answer: {reply:?}"),
    }
}

#[test]
fn a_transcript_whose_path_cannot_be_sent_is_left_out_of_its_page() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let seed = claude(root.path(), &project, 2, "Fix the build");
    let projects = Provider::Claude
        .session_root(&seed.recipe)
        .unwrap()
        .join("projects");
    let unspelled = projects.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    std::fs::create_dir_all(&unspelled).unwrap();
    let id = uuid::Uuid::new_v4();
    let record = json!({
        "type": "user",
        "sessionId": id,
        "cwd": project,
        "message": {"content": "Kept in a folder this can't spell"},
    });
    std::fs::write(unspelled.join(format!("{id}.jsonl")), format!("{record}\n")).unwrap();
    let cancel = AtomicBool::new(false);
    let (mut listing, _) = Listing::open(vec![seed], Default::default(), None, &[], &cancel);
    assert_eq!(listing.total(), 3);
    let page = listing.read(0, 3, Some(wire::PAGE_BYTES), &cancel);
    assert_eq!((page.conversations.len(), page.read), (2, 3));
    assert!(serde_json::to_string(&Reply::Read(page)).is_ok());
}

/// A device window names a channel, and checks held and interrupted
/// conversations, from the device's own histories, read as a local window
/// reads this computer's.
#[test]
fn a_device_reads_a_conversations_opening_and_checks_from_its_own_history() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let mut launch = claude(root.path(), &project, 0, "");
    let id = uuid::Uuid::new_v4().to_string();
    launch.session_id = Some(id.clone());
    // Where Claude Code keeps it: its project key is the working
    // directory with every other character a dash.
    let key: String = project
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let directory = Provider::Claude
        .session_root(&launch.recipe)
        .unwrap()
        .join("projects")
        .join(key);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("{id}.jsonl"));
    let record = json!({
        "type": "user",
        "sessionId": id,
        "cwd": project,
        "message": {
            "content": "<command-name>/steward-pr</command-name>\n<command-message>steward-pr</command-message>\n<command-args>https://github.com/owner/repo/pull/15504</command-args>\nReview every requirement in the expanded skill",
        },
    });
    std::fs::write(&path, format!("{record}\n")).unwrap();
    assert_eq!(
        crate::agent::native_history_path(&launch).as_deref(),
        Some(path.as_path())
    );

    let named = crate::opening_name(&launch);
    assert_eq!(named.as_deref(), Some("steward-pr #15504"));
    match ask(&Request::OpeningName {
        launch: launch.clone(),
    }) {
        Ok(Reply::OpeningName(name)) => assert_eq!(name, named),
        reply => panic!("unexpected reply {reply:?}"),
    }
    let mut image_prompt = record;
    image_prompt["message"]["content"] = json!([
        {"type": "text", "text": "status?"},
        {"type": "image", "source": {"type": "base64", "data": "AGg="}},
    ]);
    std::fs::write(&path, format!("{image_prompt}\n")).unwrap();
    match ask(&Request::OpeningName {
        launch: launch.clone(),
    }) {
        Ok(Reply::OpeningName(name)) => assert_eq!(name.as_deref(), Some("status?")),
        reply => panic!("unexpected reply {reply:?}"),
    }

    let mut unknown = launch.clone();
    unknown.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(matches!(
        ask(&Request::OpeningName { launch: unknown }),
        Ok(Reply::OpeningName(None))
    ));

    // The device's history of the conversation: an opening turn, then the
    // held message sent after it.
    let (first, sent) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let turn = |uuid: &str, parent: Option<&str>, text: &str| {
        json!({
            "type": "user",
            "sessionId": id,
            "uuid": uuid,
            "parentUuid": parent,
            "cwd": project,
            "message": {"role": "user", "content": text},
        })
    };
    std::fs::write(
        crate::agent::native_history_path(&launch).unwrap(),
        format!(
            "{}\n{}\n",
            turn(&first, None, "Chart revenue by quarter"),
            turn(&sent, Some(&first), "Use the corrected figures"),
        ),
    )
    .unwrap();
    let session = crate::chat::Session {
        launch: launch.clone(),
        ..crate::chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            project.clone(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap()
    };
    let anchors =
        vec![crate::model::HeldPromptAnchor::new(&session, Some(format!("{first}:0"))).unwrap()];
    let delivered = |prompt: &str| match ask(&Request::Delivered {
        session: Box::new(session.clone()),
        anchors: anchors.clone(),
        prompt: prompt.into(),
    }) {
        Ok(Reply::Delivered(delivered)) => delivered,
        reply => panic!("unexpected reply {reply:?}"),
    };
    assert!(delivered("Use the corrected figures"));
    assert!(!delivered("Something never sent"));

    // Whether each conversation moved on past its interrupted turn, in the
    // order asked.
    let point = |turn: &str| -> crate::update::in_flight::ResumePoint {
        serde_json::from_value(json!({"provider": Provider::Claude, "session": id, "turn": turn}))
            .unwrap()
    };
    let checks = vec![
        (launch.clone(), point(&first)),
        (launch.clone(), point(&sent)),
    ];
    assert_eq!(
        super::advanced(&checks, Duration::ZERO),
        [false, false],
        "out of time, both stay on offer"
    );
    match ask(&Request::Advanced { checks }) {
        Ok(Reply::Advanced(answers)) => assert_eq!(answers, [true, false]),
        reply => panic!("unexpected reply {reply:?}"),
    }
}

/// A device window's draft shows the permission mode the device's own
/// provider configuration starts it in.
#[test]
fn a_device_reads_a_drafts_permission_mode_from_its_own_configuration() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let launch = claude(root.path(), &project, 0, "");
    let ask_mode = |launch: &crate::chat::Launch| match ask(&Request::DraftPermission {
        launch: launch.clone(),
        remembered: None,
    }) {
        Ok(Reply::DraftPermission(mode)) => mode,
        reply => panic!("unexpected reply {reply:?}"),
    };
    assert_eq!(ask_mode(&launch).as_deref(), Some("manual"));
    std::fs::write(
        root.path().join("claude/settings.json"),
        r#"{"permissions":{"defaultMode":"acceptEdits"}}"#,
    )
    .unwrap();
    assert_eq!(ask_mode(&launch).as_deref(), Some("acceptEdits"));

    let codex = root.path().join("codex");
    std::fs::create_dir_all(&codex).unwrap();
    let launch = crate::chat::Launch {
        provider: Provider::Codex,
        recipe: crate::model::LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: project,
            environment: [
                ("HOME".to_owned(), root.path().to_str().unwrap().to_owned()),
                ("CODEX_HOME".to_owned(), codex.to_str().unwrap().to_owned()),
            ]
            .into(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    assert_eq!(
        ask_mode(&launch).as_deref(),
        Some("readOnly"),
        "nothing configured starts read-only"
    );
    std::fs::write(
        codex.join("config.toml"),
        "approval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n",
    )
    .unwrap();
    assert_eq!(ask_mode(&launch).as_deref(), Some("yolo"));
}

/// So does the model it runs on while nobody has chosen one.
#[test]
fn a_device_reads_a_drafts_model_from_its_own_settings() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let mut launch = claude(root.path(), &project, 0, "");
    // Whatever the tests' own environment names.
    launch
        .recipe
        .environment
        .insert("ANTHROPIC_MODEL".into(), String::new());
    let ask_model = || match ask(&Request::DraftModel {
        launch: launch.clone(),
    }) {
        Ok(Reply::DraftModel(model)) => model,
        reply => panic!("unexpected reply {reply:?}"),
    };
    assert_eq!(ask_model(), None);
    std::fs::write(
        root.path().join("claude/settings.json"),
        r#"{"model":"haiku"}"#,
    )
    .unwrap();
    assert_eq!(ask_model().as_deref(), Some("haiku"));
}

#[test]
fn a_device_checks_the_remembered_mode_in_the_bound_account_home() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let launch = claude(root.path(), &project, 0, "");
    let ask_preference = || match ask(&Request::DraftPermission {
        launch: launch.clone(),
        remembered: Some("bypassPermissions".into()),
    }) {
        Ok(Reply::DraftPermissionResolved(resolution)) => resolution,
        reply => panic!("unexpected reply {reply:?}"),
    };
    assert_eq!(
        ask_preference(),
        wire::DraftPermissionResolution {
            mode: Some("bypassPermissions".into()),
            apply_remembered: true,
        }
    );
    std::fs::write(
        root.path().join("claude/settings.json"),
        r#"{"permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
    assert_eq!(
        ask_preference(),
        wire::DraftPermissionResolution {
            mode: Some("auto".into()),
            apply_remembered: true,
        },
        "the nearest stricter mode, not the account's own default"
    );

    let project_settings = project.join(".claude");
    std::fs::create_dir(&project_settings).unwrap();
    std::fs::write(
        project_settings.join("settings.json"),
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();
    assert_eq!(
        ask_preference(),
        wire::DraftPermissionResolution {
            mode: Some("auto".into()),
            apply_remembered: true,
        },
        "the checkout's own default doesn't stand in either"
    );
    assert!(matches!(
        ask(&Request::DraftPermission { launch: launch.clone(), remembered: None }).unwrap(),
        Reply::DraftPermission(Some(mode)) if mode == "manual"
    ));
    assert!(matches!(
        ask(&Request::DraftPermission { launch, remembered: Some("plan".into()) }).unwrap(),
        Reply::DraftPermissionResolved(wire::DraftPermissionResolution { mode: Some(mode), apply_remembered: true }) if mode == "plan"
    ));
}

/// Whether `text` is anywhere in the catalog at `store`.
fn keeps(store: &Path, text: &str) -> bool {
    ["", "-wal"].iter().any(|suffix| {
        let mut name = store.as_os_str().to_owned();
        name.push(suffix);
        let bytes = std::fs::read(name).unwrap_or_default();
        bytes
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    })
}

#[test]
fn a_deleted_conversation_leaves_the_catalog_its_accounts_share() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let store = root.path().join("cache/resume-catalog-device");
    let seeds = ["marmalade", "rhubarb"].map(|word| {
        let home = root.path().join(word);
        std::fs::create_dir_all(&home).unwrap();
        (word, claude(&home, &project, 2, word))
    });
    let cache = Arc::<Cache>::default();
    let list = |seed: &crate::chat::Launch| {
        let cancel = AtomicBool::new(false);
        let (listing, _) = Listing::open(
            vec![seed.clone()],
            cache.clone(),
            Some(store.clone()),
            &[],
            &cancel,
        );
        let mut listing = listing.shared();
        let total = listing.total();
        listing.read(0, total, None, &cancel);
        total
    };
    for (word, seed) in &seeds {
        assert_eq!(list(seed), 2);
        assert!(keeps(&store, word));
    }

    // Listing one account's history forgets what was deleted from another's.
    let folder = |word: &str| root.path().join(word).join("claude/projects/project");
    std::fs::remove_dir_all(folder("marmalade")).unwrap();
    assert_eq!(list(&seeds[1].1), 2);
    assert!(!keeps(&store, "marmalade"));
    assert!(keeps(&store, "rhubarb"));

    // So does listing one that has none left.
    std::fs::remove_dir_all(folder("rhubarb")).unwrap();
    assert_eq!(list(&seeds[1].1), 0);
    assert!(!keeps(&store, "rhubarb"));
}
