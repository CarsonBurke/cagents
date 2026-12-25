/// The conversation the tests' lists are of.
const CONVERSATION: crate::model::TerminalId =
    crate::model::TerminalId::from_uuid(uuid::Uuid::from_u128(1));
use super::fixture::{fixture, fixture_list, repository, row};
use super::*;
use crate::ui_controls::OPEN_HOLDS_FOR_MS;
use crate::work::TranscriptCoverage;

fn key(url: &str) -> PullRequestKey {
    addressed(url).expect("a pull request address").0
}

#[test]
fn only_a_pull_requests_or_an_issues_own_address_is_recognized() {
    let found = key("https://github.com/acme/widgets/pull/20");
    assert_eq!(found.number, 20);
    assert_eq!(found.repository.owner, "acme");
    let kind = |address| addressed(address).map(|(_, kind)| kind);
    assert_eq!(
        kind("https://github.com/acme/widgets/pull/20/"),
        Some(ReferenceKind::PullRequest)
    );
    assert_eq!(
        kind("https://ghe.example.com/acme/widgets/pull/3"),
        Some(ReferenceKind::PullRequest)
    );
    assert_eq!(
        kind("https://github.com/acme/widgets/issues/20"),
        Some(ReferenceKind::Issue)
    );
    // An owner or a repository may be called `pull`.
    assert_eq!(
        addressed("https://github.com/pull/widgets/issues/7"),
        Some((
            PullRequestKey::from_issue_url("https://github.com/pull/widgets/issues/7").unwrap(),
            ReferenceKind::Issue
        ))
    );
    for other in [
        "https://github.com/acme/widgets/pull/20/files",
        "https://github.com/acme/widgets/pull/20#issuecomment-1",
        "https://github.com/acme/widgets/pull/20?w=1",
        "https://github.com/acme/widgets/issues/20#issuecomment-1",
        "https://github.com/acme/widgets/issues/20/timeline",
        "https://github.com/acme/widgets/issues/new",
        "https://github.com/acme/widgets/issues",
        "https://api.github.com/repos/acme/widgets/issues/20",
        "https://github.com/acme/widgets/pull/new",
        "https://github.com/acme/widgets/pull/0",
        "http://github.com/acme/widgets/pull/20",
        "src/pull/20.rs:3",
    ] {
        assert!(addressed(other).is_none(), "{other}");
    }
}

#[test]
fn a_label_names_the_number_state_and_shortened_title() {
    let labels = fixture();
    let open = labels.label(
        &key("https://github.com/acme/widgets/pull/20"),
        ReferenceKind::PullRequest,
    );
    assert_eq!(open.text, "#20\u{a0}Retry stalled daemon handshakes");
    assert_eq!(
        open.glyph,
        Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
    );
    let draft = labels.label(
        &key("https://github.com/acme/widgets/pull/9"),
        ReferenceKind::PullRequest,
    );
    assert_eq!(
        draft.glyph,
        Some(ReferenceState::PullRequest(WorktreePullRequestState::Draft))
    );
    // Owner and name compare without case, as GitHub's do.
    let merged = labels.label(
        &key("https://github.com/ACME/Widgets/pull/21"),
        ReferenceKind::PullRequest,
    );
    assert_eq!(merged.text, "#21\u{a0}Trim sidebar row padding");
}

#[test]
fn a_tip_gives_the_whole_title_the_state_in_words_and_the_address() {
    let labels = fixture();
    let address = "https://github.com/acme/widgets/pull/9";
    // A small glyph only suggests a state; the tip says it.
    assert_eq!(
        labels
            .label(&key(address), ReferenceKind::PullRequest)
            .tip(address),
        format!("#9 Cache worktree status between scans\nDraft · {address}")
    );
    let address = "https://github.com/acme/widgets/pull/22";
    let long = labels.label(&key(address), ReferenceKind::PullRequest);
    assert!(long.text.ends_with('…'));
    assert_eq!(
        long.tip(address),
        format!(
            "#22 fix(ui): measure the inspector sections rather than estimate their height\nOpen · {address}"
        )
    );
}

#[test]
fn another_repositorys_pull_request_is_named_in_full() {
    let labels = fixture();
    let closed = labels.label(
        &key("https://github.com/acme/tools/pull/4"),
        ReferenceKind::PullRequest,
    );
    assert_eq!(
        closed.text,
        "acme/\u{2060}tools#4\u{a0}Old sidebar experiment"
    );
    assert_eq!(
        closed.glyph,
        Some(ReferenceState::PullRequest(
            WorktreePullRequestState::Closed
        ))
    );
    // The same owner and name on another host is another repository.
    let elsewhere = labels.label(
        &key("https://ghe.example.com/acme/widgets/pull/20"),
        ReferenceKind::PullRequest,
    );
    assert_eq!(elsewhere.text, "acme/\u{2060}widgets#20");
}

#[test]
fn an_unknown_pull_request_reads_as_its_reference_never_its_address() {
    let labels = fixture();
    let unknown = labels.label(
        &key("https://github.com/acme/widgets/pull/30"),
        ReferenceKind::PullRequest,
    );
    assert_eq!((unknown.glyph, unknown.text.as_str()), (None, "#30"));
    assert_eq!(
        unknown.tip("https://github.com/acme/widgets/pull/30"),
        "#30\nState unknown · https://github.com/acme/widgets/pull/30"
    );
    // Before any list arrives the conversation's repository is unknown.
    assert_eq!(
        Labels::default()
            .label(
                &key("https://github.com/acme/widgets/pull/30"),
                ReferenceKind::PullRequest
            )
            .text,
        "acme/\u{2060}widgets#30"
    );
}

#[test]
fn a_long_title_is_cut_at_a_word_with_an_ellipsis() {
    assert_eq!(
        shortened(
            "fix(ui): measure the inspector sections rather than estimate their height",
            40
        ),
        "fix(ui): measure the inspector sections…"
    );
    // A single long word is cut where the limit falls.
    let long = "x".repeat(60);
    assert_eq!(shortened(&long, 40), format!("{}…", "x".repeat(39)));
    // Whitespace inside a title never lets the label wrap.
    assert_eq!(shortened("Two\n  lines", 40), "Two lines");
    // Characters, not bytes, are counted.
    let wide = "é".repeat(40);
    assert_eq!(shortened(&wide, 40), wide);
}

#[test]
fn named_pull_requests_are_listed_once() {
    let keys = named(
        "See https://github.com/acme/widgets/pull/20, \
             [again](https://github.com/acme/widgets/pull/20) and https://github.com/acme/tools/pull/4.",
    );
    assert_eq!(
        keys,
        [
            Named::Link(key("https://github.com/acme/widgets/pull/20")),
            Named::Link(key("https://github.com/acme/tools/pull/4")),
        ]
    );
    assert!(named("no links here").is_empty());
}

#[test]
fn append_only_names_match_a_whole_scan_at_every_boundary() {
    let text = concat!(
        "See #20 and #21 in the notes. Then acme/my\\_repo#20x, ",
        "other/tools#20.5 and (https://github.com/acme/widgets/pull/21/files).\n",
        "Try `gh pr view -R other/tools` or `gh api repos/acme/tools/issues/20`.\u{2003}",
        "#1 and #2: 長い答え, with https://ghe.example.com/acme/tools/pull/30?state=1",
    );
    let mut links = NamedLinks::default();
    for end in text.char_indices().map(|(at, _)| at).chain([text.len()]) {
        let prefix = &text[..end];
        assert_eq!(&*links.update(prefix), named(prefix), "{prefix:?}");
    }
}

#[test]
fn plain_appends_reuse_the_named_links() {
    let mut links = NamedLinks::default();
    let mut text = String::from("See https://github.com/acme/tools/pull/20 and #21. ");
    let first = links.update(&text);
    for suffix in ["続き", " here", "\n\nAnother paragraph."] {
        text.push_str(suffix);
        assert!(Arc::ptr_eq(&links.update(&text), &first));
    }
}

#[test]
fn an_inspector_list_replaces_the_one_before_it() {
    let list = |title: &str| ConversationPullRequests {
        issues: Vec::new(),
        generated_at_unix_ms: 0,
        repository: Some(repository("acme", "widgets")),
        pull_requests: vec![row(
            "acme",
            "widgets",
            20,
            Some((title, PullRequestState::Open, false)),
        )],
        transcript: TranscriptCoverage::Complete,
        forge_error: None,
        worktrees: Vec::new(),
    };
    let mut inspected = Inspected::default();
    let board = Board::default();
    let title = |inspected: &Inspected| {
        board
            .labels(None, inspected, &Tooled::default(), true)
            .label(
                &key("https://github.com/acme/widgets/pull/20"),
                ReferenceKind::PullRequest,
            )
            .text
    };
    assert!(inspected.accept(CONVERSATION, &Arc::new(list("Third")), 0));
    assert!(
        !inspected.accept(CONVERSATION, &Arc::new(list("Third")), 0),
        "nothing changed"
    );
    assert_eq!(title(&inspected), "#20\u{a0}Third");
    assert!(inspected.accept(CONVERSATION, &Arc::new(list("Again")), 0));
    assert_eq!(title(&inspected), "#20\u{a0}Again");
    // Another conversation's list replaces this one's, whatever its count.
    let other = crate::model::TerminalId::from_uuid(uuid::Uuid::from_u128(2));
    assert!(inspected.accept(other, &Arc::new(list("Other")), 0));
    assert_eq!(inspected.conversation(), Some(other));
    assert_eq!(title(&inspected), "#20\u{a0}Other");
}

#[test]
fn a_poll_rebuilds_only_its_project_and_relabels_only_what_it_changed() {
    let project = |name: &str, numbers: &[(u64, WorktreePullRequestState)]| {
        let id = ProjectId::new();
        let mut sidebar = SidebarProject::new(
            id,
            crate::repository::RepositoryId(id.as_uuid()),
            name.into(),
            format!("/w/{name}").into(),
            Vec::new(),
            Vec::new(),
        );
        sidebar.replace_pull_requests(listing(name, id, numbers));
        sidebar
    };
    let mut projects = [
        project("widgets", &[(20, WorktreePullRequestState::Open)]),
        project("tools", &[(5, WorktreePullRequestState::Open)]),
    ];
    let mut board = Board::default();
    let none = |_| None;
    assert!(board.refresh(&projects, none, just_polled, 0));
    let before = board.labels(None, &Inspected::default(), &Tooled::default(), false);

    // A poll of the first project that saw #21 open and nothing else.
    let first = projects[0].id;
    projects[0].replace_pull_requests(listing(
        "widgets",
        first,
        &[
            (20, WorktreePullRequestState::Open),
            (21, WorktreePullRequestState::Open),
        ],
    ));
    assert!(board.refresh(&projects, none, just_polled, 0));
    let after = board.labels(None, &Inspected::default(), &Tooled::default(), false);
    assert!(Arc::ptr_eq(&before.board[1], &after.board[1]), "tools kept");
    let widgets = |number| key(&format!("https://github.com/acme/widgets/pull/{number}"));
    assert!(before.reads_alike(&after, &widgets(20).into()));
    assert!(!before.reads_alike(&after, &widgets(21).into()));
    assert!(before.reads_alike(&after, &key("https://github.com/acme/tools/pull/5").into()));
    assert!(
        before.reads_alike(&after, &widgets(99).into()),
        "known to neither"
    );

    // A pull request both list reads as the first project says, so the
    // second's poll changes nothing it shows.
    let second = projects[1].id;
    projects[1].replace_pull_requests(
        listing("tools", second, &[(5, WorktreePullRequestState::Open)])
            .into_iter()
            .chain(listing(
                "widgets",
                second,
                &[(20, WorktreePullRequestState::Closed)],
            ))
            .collect(),
    );
    assert!(board.refresh(&projects, none, just_polled, 0));
    let shadowed = board.labels(None, &Inspected::default(), &Tooled::default(), false);
    assert!(after.reads_alike(&shadowed, &widgets(20).into()));
    assert_eq!(
        shadowed
            .label(&widgets(20), ReferenceKind::PullRequest)
            .glyph,
        Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
    );
}

fn just_polled(_: ProjectId) -> Option<u64> {
    Some(0)
}

/// What a project's poll lists of `acme/name`.
fn listing(
    name: &str,
    project: ProjectId,
    numbers: &[(u64, WorktreePullRequestState)],
) -> Vec<crate::sidebar::SidebarPullRequest> {
    numbers
        .iter()
        .map(|&(number, state)| {
            let mut row = crate::sidebar::SidebarPullRequest::new(
                project,
                number,
                format!("Change {number}"),
                format!("https://github.com/acme/{name}/pull/{number}")
                    .parse()
                    .unwrap(),
                format!("change-{number}"),
                None,
                false,
                crate::sidebar::CheckStatus::Unknown,
            );
            row.state = Some(state);
            row
        })
        .collect()
}

#[test]
fn a_project_listing_labels_a_link_before_the_inspector_does() {
    let project = ProjectId::new();
    let url = "https://github.com/acme/widgets/pull/20";
    let mut row = crate::sidebar::SidebarPullRequest::new(
        project,
        20,
        "Retry stalled daemon handshakes".into(),
        url.parse().unwrap(),
        "retry".into(),
        None,
        false,
        crate::sidebar::CheckStatus::Unknown,
    );
    row.state = Some(WorktreePullRequestState::Merged);
    let mut sidebar = SidebarProject::new(
        project,
        crate::repository::RepositoryId(project.as_uuid()),
        "widgets".into(),
        "/w/widgets".into(),
        Vec::new(),
        Vec::new(),
    );
    let mut board = Board::default();
    let acme_widgets = repository("acme", "widgets");
    let widgets = |_| Some(&acme_widgets);
    assert!(board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0));
    assert!(
        !board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0),
        "unchanged"
    );
    let generation = board.generation();
    sidebar.replace_pull_requests(vec![row.clone()]);
    assert!(board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0));
    assert_eq!(board.generation(), generation + 1);
    // The same list again is no change.
    sidebar.replace_pull_requests(vec![row]);
    assert!(!board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0));

    let mut inspected = Inspected::default();
    inspected.accept(CONVERSATION, &Arc::new(fixture_list()), 0);
    let label = board
        .labels(Some(project), &inspected, &Tooled::default(), true)
        .label(&key(url), ReferenceKind::PullRequest);
    assert_eq!(
        label.glyph,
        Some(ReferenceState::PullRequest(
            WorktreePullRequestState::Merged
        ))
    );
    assert_eq!(label.text, "#20\u{a0}Retry stalled daemon handshakes");
    // A pull request only the inspector listed still reads from it.
    let only_listed = board
        .labels(Some(project), &inspected, &Tooled::default(), true)
        .label(
            &key("https://github.com/acme/widgets/pull/21"),
            ReferenceKind::PullRequest,
        );
    assert_eq!(
        only_listed.glyph,
        Some(ReferenceState::PullRequest(
            WorktreePullRequestState::Merged
        ))
    );
    // One neither holds is its reference alone.
    let unknown = board
        .labels(
            Some(project),
            &Inspected::default(),
            &Tooled::default(),
            false,
        )
        .label(
            &key("https://github.com/acme/widgets/pull/77"),
            ReferenceKind::PullRequest,
        );
    assert_eq!((unknown.glyph, unknown.text.as_str()), (None, "#77"));
}

/// A listing holds only the newest pull requests, but every number before
/// them was given to an issue or a pull request, so it links without asking
/// GitHub which.
#[test]
fn a_number_older_than_the_listing_links_without_being_looked_up() {
    let project = ProjectId::new();
    let mut sidebar = SidebarProject::new(
        project,
        crate::repository::RepositoryId(project.as_uuid()),
        "widgets".into(),
        "/w/widgets".into(),
        Vec::new(),
        Vec::new(),
    );
    let widgets = repository("Acme", "Widgets");
    let mut board = Board::default();
    let mut labels = |numbers: &[(u64, WorktreePullRequestState)]| {
        sidebar.replace_pull_requests(listing("widgets", project, numbers));
        board.refresh(
            std::slice::from_ref(&sidebar),
            |_| Some(&widgets),
            just_polled,
            0,
        );
        Arc::new(board.labels(
            Some(project),
            &Inspected::default(),
            &Tooled::default(),
            false,
        ))
    };
    let open = WorktreePullRequestState::Open;
    let before = labels(&[(300, open), (299, open)]);
    let source = "Review #211, acme/widgets#212 and #300, not #301 or #0.";
    let read = |source: &str| {
        let content = super::super::markdown::Content::parse_labelled(source, before.clone());
        let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
            panic!("one paragraph");
        };
        text.clone()
    };
    let linked = |source: &str| {
        let style = crate::design::markdown_settings(
            &cosmic::Theme::dark(),
            crate::design::TEXT_TRANSCRIPT,
        )
        .style;
        let mut links = read(source)
            .spans(style)
            .iter()
            .filter_map(|span| span.link.as_deref().map(str::to_owned))
            .collect::<Vec<_>>();
        links.dedup();
        links
    };
    assert_eq!(
        linked(source),
        [
            "https://github.com/acme/widgets/issues/211",
            "https://github.com/acme/widgets/issues/212",
            "https://github.com/acme/widgets/pull/300",
        ]
    );
    let text = read(source);
    assert_eq!(copied(&text, 0..text.plain().len()), source);
    let older = key("https://github.com/acme/widgets/pull/211");
    let label = before.reference_label(&older, "#211");
    assert_eq!((label.glyph, label.kind), (None, ReferenceKind::Numbered));

    // No project lists the other repository, and naming it leaves the bare
    // number ambiguous.
    assert!(linked("Port #211 to acme/tools#212.").is_empty());

    // A small number is more often a step or an option than an old issue,
    // unless the repository is named with it.
    let small = "Option #2 is the #1 priority after step #30, unlike acme/widgets#30.";
    assert_eq!(linked(small), ["https://github.com/acme/widgets/issues/30"]);
    // The address written after a number says more than the number.
    assert_eq!(
        linked("See #211 (https://github.com/acme/widgets/pull/211)."),
        [
            "https://github.com/acme/widgets/issues/211",
            "https://github.com/acme/widgets/pull/211",
        ]
    );

    // A newer pull request makes only the numbers up to it links.
    let after = labels(&[(301, open), (300, open), (299, open)]);
    let bare = |number| {
        Named::Reference(Reference {
            repository: None,
            number,
        })
    };
    assert!(before.reads_alike(&after, &bare(211)));
    assert!(before.reads_alike(&after, &bare(302)));
    assert!(!before.reads_alike(&after, &bare(301)));
}

/// The sidebar, Projects and the Work board hold a project's pull
/// requests by the rule the chat's links follow, from the same poll, so
/// one pull request never reads as open in one place and as unknown in
/// another.
#[test]
fn the_sidebar_shows_a_state_exactly_while_the_chat_links_do() {
    use WorktreePullRequestState::{Closed, Draft, Merged, Open};
    let id = ProjectId::new();
    let mut project = SidebarProject::new(
        id,
        crate::repository::RepositoryId(id.as_uuid()),
        "widgets".into(),
        "/w/widgets".into(),
        Vec::new(),
        Vec::new(),
    );
    let states = [(20, Open), (21, Merged), (22, Closed), (23, Draft)];
    project.replace_pull_requests(listing("widgets", id, &states));
    let mut projects = [project];
    let polled_at = Some(1_000);
    let nothing = Inspected::default();
    let mut board = Board::default();
    let open_lapse = Open.holds_until(polled_at);
    let closed_lapse = Closed.holds_until(polled_at);
    for now in [
        2_000,
        open_lapse - 1,
        open_lapse,
        closed_lapse - 1,
        closed_lapse,
    ] {
        projects[0].hold_pull_requests(Holds::at(now, polled_at));
        board.refresh(&projects, |_| None, |_| polled_at, now);
        let labels = board.labels(None, &nothing, &Tooled::default(), true);
        for row in projects[0].display_pull_requests() {
            let link = labels
                .label(&key(row.url.as_str()), ReferenceKind::PullRequest)
                .glyph;
            assert_eq!(
                link,
                row.shown_state().map(ReferenceState::PullRequest),
                "#{} at {now}",
                row.number
            );
            assert_eq!(
                row.state_lapsed(),
                link.is_none(),
                "#{} at {now}",
                row.number
            );
        }
    }
    assert_eq!(
        projects[0]
            .display_pull_requests()
            .iter()
            .map(|row| row.shown_state())
            .collect::<Vec<_>>(),
        [None, Some(Merged), None, None]
    );
}

#[test]
fn a_state_shows_only_while_a_recent_read_confirms_it() {
    use WorktreePullRequestState::{Closed, Draft, Merged, Open};
    let id = ProjectId::new();
    let mut project = SidebarProject::new(
        id,
        crate::repository::RepositoryId(id.as_uuid()),
        "widgets".into(),
        "/w/widgets".into(),
        Vec::new(),
        Vec::new(),
    );
    let states = [(20, Open), (21, Merged), (22, Closed), (23, Draft)];
    project.replace_pull_requests(listing("widgets", id, &states));
    let projects = [project];
    let polled = |_| Some(1_000);
    let mut board = Board::default();
    let shown = |board: &Board, inspected: &Inspected| {
        let labels = board.labels(None, inspected, &Tooled::default(), true);
        [20, 21, 22, 23].map(|number| {
            let label = labels.label(
                &key(&format!("https://github.com/acme/widgets/pull/{number}")),
                ReferenceKind::PullRequest,
            );
            assert!(
                label
                    .text
                    .ends_with(&format!("#{number}\u{a0}Change {number}"))
            );
            label.glyph.map(|state| match state {
                ReferenceState::PullRequest(state) => state,
                ReferenceState::Issue(_) => panic!("a pull request's label"),
            })
        })
    };
    let nothing = Inspected::default();
    assert!(board.refresh(&projects, |_| None, polled, 2_000));
    assert_eq!(
        shown(&board, &nothing),
        [Some(Open), Some(Merged), Some(Closed), Some(Draft)]
    );
    // Nothing new is read, and nothing says so: time alone takes the
    // state away, when the index said it would.
    let lapse = board.lapses_at().unwrap();
    assert!(!board.refresh(&projects, |_| None, polled, lapse - 1));
    assert!(board.refresh(&projects, |_| None, polled, lapse));
    assert_eq!(
        shown(&board, &nothing),
        [None, Some(Merged), Some(Closed), None]
    );
    let lapse = board.lapses_at().unwrap();
    assert!(board.refresh(&projects, |_| None, polled, lapse));
    assert_eq!(shown(&board, &nothing), [None, Some(Merged), None, None]);
    assert_eq!(board.lapses_at(), None);

    // While the window's poll is behind, the daemon's fresher read of one
    // shows, until it too is old.
    let mut open = row(
        "acme",
        "widgets",
        20,
        Some(("Named elsewhere", PullRequestState::Open, false)),
    );
    open.observed_at_unix_ms = Some(lapse);
    let list = Arc::new(ConversationPullRequests {
        issues: Vec::new(),
        pull_requests: vec![open],
        ..fixture_list()
    });
    let mut inspected = Inspected::default();
    assert!(inspected.accept(CONVERSATION, &list, lapse));
    let before = board.labels(None, &inspected, &Tooled::default(), true);
    assert_eq!(shown(&board, &inspected)[0], Some(Open));
    let lapse = inspected.lapses_at().unwrap();
    inspected.lapse(lapse - 1);
    assert_eq!(shown(&board, &inspected)[0], Some(Open));
    inspected.lapse(lapse);
    assert_eq!(shown(&board, &inspected)[0], None);
    let after = board.labels(None, &inspected, &Tooled::default(), true);
    let link = key("https://github.com/acme/widgets/pull/20").into();
    assert!(!before.reads_alike(&after, &link), "drawn again");

    // The poll succeeding again confirms the same rows.
    assert!(board.refresh(&projects, |_| None, |_| Some(lapse), lapse));
    assert_eq!(shown(&board, &inspected)[0], Some(Open));

    // A merge the poll has not seen yet shows at once, and stays.
    let polled = board.labels(None, &inspected, &Tooled::default(), true);
    let merged = row(
        "acme",
        "widgets",
        20,
        Some(("Named elsewhere", PullRequestState::Merged, false)),
    );
    let list = Arc::new(ConversationPullRequests {
        issues: Vec::new(),
        pull_requests: vec![merged],
        ..fixture_list()
    });
    assert!(inspected.accept(CONVERSATION, &list, lapse));
    assert_eq!(shown(&board, &inspected)[0], Some(Merged));
    let seen = board.labels(None, &inspected, &Tooled::default(), true);
    assert!(!polled.reads_alike(&seen, &link), "drawn again");
}

#[test]
fn a_pull_request_only_an_unwatched_list_names_keeps_its_title_without_a_state() {
    let mut inspected = Inspected::default();
    inspected.accept(CONVERSATION, &Arc::new(fixture_list()), 0);
    let board = Board::default();
    let url = "https://github.com/acme/widgets/pull/20";
    let watched = board.labels(None, &inspected, &Tooled::default(), true);
    let unwatched = board.labels(None, &inspected, &Tooled::default(), false);
    let label = unwatched.label(&key(url), ReferenceKind::PullRequest);
    assert_eq!(label.glyph, None);
    assert_eq!(
        label.text,
        watched.label(&key(url), ReferenceKind::PullRequest).text
    );
    assert!(
        label.tip(url).contains("State unknown"),
        "{}",
        label.tip(url)
    );
    assert!(!watched.reads_alike(&unwatched, &key(url).into()));
    assert!(watched.reads_alike(
        &board.labels(None, &inspected, &Tooled::default(), true),
        &key(url).into()
    ));
    // One no source names reads the same either way.
    let unknown = key("https://github.com/acme/widgets/pull/77");
    assert!(watched.reads_alike(&unwatched, &unknown.into()));
}

/// The one paragraph `markdown` parses to, with the fixture's labels.
fn paragraph(markdown: &str) -> super::super::markdown::Text {
    let content = super::super::markdown::Content::parse_labelled(markdown, Arc::new(fixture()));
    let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
        panic!("one paragraph: {:?}", content.items().len());
    };
    text.clone()
}

fn copied(text: &super::super::markdown::Text, range: std::ops::Range<usize>) -> String {
    let plain = text.plain();
    match text.inlines() {
        Some(inlines) => inlines.copy(&plain, range),
        None => plain[range].to_owned(),
    }
}

const OPEN: &str = "https://github.com/acme/widgets/pull/20";

#[test]
fn a_bare_address_reads_as_its_label_and_copies_as_itself() {
    let source = format!("Opened {OPEN}, then <https://github.com/acme/tools/pull/4>.");
    let text = paragraph(&source);
    let plain = text.plain();
    assert_eq!(
        &*plain,
        "Opened \u{2007}\u{2007}#20\u{a0}Retry stalled daemon handshakes, \
             then \u{2007}\u{2007}acme/\u{2060}tools#4\u{a0}Old sidebar experiment."
    );
    // Every part of a label opens its pull request.
    let style =
        crate::design::markdown_settings(&cosmic::Theme::dark(), crate::design::TEXT_TRANSCRIPT)
            .style;
    let spans = text.spans(style);
    let linked = spans
        .iter()
        .filter(|span| span.link.as_deref() == Some(OPEN))
        .map(|span| span.text.as_ref())
        .collect::<String>();
    assert_eq!(
        linked,
        "\u{2007}\u{2007}#20\u{a0}Retry stalled daemon handshakes"
    );
    let inlines = text.inlines().expect("labelled links");
    assert_eq!(inlines.glyphs.len(), 2);
    assert_eq!(
        inlines.glyphs[0].1,
        ReferenceState::PullRequest(WorktreePullRequestState::Open)
    );
    // The glyph is drawn over its own room.
    assert_eq!(spans[inlines.glyphs[0].0].text.as_ref(), GLYPH_SPACE);
    assert!(
        inlines
            .tip(inlines.glyphs[1].0)
            .unwrap()
            .text()
            .contains("Closed")
    );
    // Copy gives the source's addresses back, whole even when only part
    // of a label is selected.
    assert_eq!(
        copied(&text, 0..plain.len()),
        format!("Opened {OPEN}, then https://github.com/acme/tools/pull/4.")
    );
    let within = plain.find("stalled").unwrap();
    assert_eq!(copied(&text, within..within + 3), OPEN);
    assert_eq!(copied(&text, 0..6), "Opened");
}

#[test]
fn a_link_with_its_own_words_keeps_them_after_the_glyph() {
    let text = paragraph(&format!("Fixed in [the **retry** change]({OPEN})."));
    let plain = text.plain();
    assert_eq!(&*plain, "Fixed in \u{2007}\u{2007}the retry change.");
    let style =
        crate::design::markdown_settings(&cosmic::Theme::dark(), crate::design::TEXT_TRANSCRIPT)
            .style;
    // The author's emphasis survives.
    let spans = text.spans(style);
    assert!(spans.iter().any(|span| {
        span.text.as_ref() == "retry"
            && span.link.as_deref() == Some(OPEN)
            && span
                .font
                .is_some_and(|font| font.weight == iced::font::Weight::Bold)
    }));
    // The glyph's room copies as nothing; the words as they are.
    assert_eq!(copied(&text, 0..plain.len()), "Fixed in the retry change.");
    let inlines = text.inlines().unwrap();
    assert!(
        inlines
            .tip(inlines.glyphs[0].0)
            .unwrap()
            .text()
            .starts_with("#20 Retry")
    );
}

#[test]
fn a_link_with_code_in_its_words_has_one_glyph_before_them() {
    for source in [
        format!("[the `retry` fix]({OPEN})"),
        format!("[`retry` fix]({OPEN})"),
    ] {
        let text = paragraph(&source);
        let plain = text.plain();
        assert!(plain.starts_with(GLYPH_SPACE), "{plain:?}");
        assert_eq!(plain.matches(GLYPH_SPACE).count(), 1, "{plain:?}");
        assert_eq!(text.inlines().unwrap().glyphs.len(), 1);
    }
    // Wholly code, it is the author's literal text.
    let text = paragraph(&format!("[`{OPEN}`]({OPEN})"));
    assert!(text.inlines().is_none());
}

#[test]
fn find_reads_a_labels_joining_spaces_as_spaces() {
    let text = paragraph(OPEN);
    assert!(super::super::find::first(&text.plain(), "#20 retry stalled").is_some());
    let text = paragraph("https://github.com/acme/tools/pull/4");
    assert!(super::super::find::first(&text.plain(), "acme/tools#4 old").is_some());
}

#[test]
fn find_reads_a_messages_addresses_as_their_labels() {
    let labels = fixture();
    assert_eq!(
        rendition(
            &format!("Opened {OPEN}, see <https://github.com/acme/tools/pull/4> and {OPEN}/files."),
            &labels
        )
        .as_deref(),
        Some(
            "Opened #20\u{a0}Retry stalled daemon handshakes, see \
                 <acme/\u{2060}tools#4\u{a0}Old sidebar experiment> and \
                 https://github.com/acme/widgets/pull/20/files."
        )
    );
    assert_eq!(rendition("No pull requests here.", &labels), None);
    // What shows as written is read as written.
    for source in [
        format!("Run `gh pr view {OPEN}`."),
        format!("```\ngh pr view {OPEN}\n```"),
        format!("See [the retry change]({OPEN})."),
        format!("See [the retry change](<{OPEN}>)."),
        format!("See [the retry change][retry].\n\n[retry]: {OPEN}"),
    ] {
        assert_eq!(rendition(&source, &labels), None, "{source}");
    }
    // A lone backtick is not code.
    assert_eq!(
        rendition(&format!("A ` then {OPEN}"), &labels).as_deref(),
        Some("A ` then #20\u{a0}Retry stalled daemon handshakes")
    );
    assert_eq!(
        rendition("https://github.com/acme/widgets/pull/20/files", &labels),
        None
    );
}

#[test]
fn a_title_cannot_reorder_or_break_the_sentence_around_it() {
    assert_eq!(
        displayable("Fix\u{202e}txt.exe\u{2069} the\u{7}\u{200f} parser\nnow"),
        "Fixtxt.exe the parser\nnow"
    );
}

#[test]
fn a_label_breaks_only_between_its_titles_words() {
    let labels = fixture();
    for (url, words) in [
        (
            "https://github.com/acme/tools/pull/4",
            ["sidebar", "experiment"].as_slice(),
        ),
        (
            "https://github.com/acme/widgets/pull/22",
            ["measure", "the", "inspector", "sections…"].as_slice(),
        ),
    ] {
        let label = labels.label(&key(url), ReferenceKind::PullRequest).text;
        let breaks = unicode_linebreak::linebreaks(&label)
            .map(|(at, _)| at)
            .collect::<Vec<_>>();
        // Never after the glyph's number, inside `owner/repo` or in the
        // first word; only before each later word, and at the end.
        let expected = words
            .iter()
            .map(|word| label.find(&format!(" {word}")).unwrap() + 1)
            .chain([label.len()])
            .collect::<Vec<_>>();
        assert_eq!(breaks, expected, "{label:?}");
    }
}

#[test]
fn other_links_and_code_stay_as_written() {
    for source in [
        format!("`{OPEN}`"),
        format!("{OPEN}/files"),
        "`https://github.com/acme/widgets/issues/20`".to_owned(),
        "https://github.com/acme/widgets/issues/20#issuecomment-1".to_owned(),
        // Gitea, Forgejo and others write an issue's address alike.
        "https://codeberg.org/acme/widgets/issues/20".to_owned(),
        "[docs](https://example.com/pull/20)".to_owned(),
    ] {
        let text = paragraph(&source);
        assert!(text.inlines().is_none(), "{source}");
        assert!(!text.plain().contains(GLYPH_SPACE), "{source}");
    }
    for (source, shown) in [
        (format!("`{OPEN}`"), OPEN.to_owned()),
        (format!("{OPEN}/files"), format!("{OPEN}/files")),
    ] {
        assert_eq!(&*paragraph(&source).plain(), shown);
    }
}

#[test]
fn an_unknown_pull_request_still_reads_as_a_reference_without_a_glyph() {
    let text = paragraph("https://github.com/acme/widgets/pull/30");
    assert_eq!(&*text.plain(), "#30");
    let inlines = text
        .inlines()
        .expect("the reference stands for the address");
    assert!(inlines.glyphs.is_empty(), "{:?}", inlines.glyphs);
    assert_eq!(
        inlines.tips[0].1.text(),
        "#30\nState unknown · https://github.com/acme/widgets/pull/30"
    );
}

/// The references `text` shows, as written.
fn shown_references(text: &str) -> Vec<&str> {
    references(text, 0..text.len())
        .map(|(range, _)| &text[range])
        .collect()
}

#[test]
fn a_reference_is_a_whole_token_as_github_links_one() {
    for (text, found) in [
        ("#13076, with 6 brokers in beta.", ["#13076"].as_slice()),
        ("(#12)", &["#12"]),
        ("Fixed in #12.", &["#12"]),
        ("#12: done", &["#12"]),
        ("#12, #14's", &["#12", "#14"]),
        ("#12.", &["#12"]),
        ("\"#12\" and '#13'", &["#12", "#13"]),
        ("acme/tools#4, then #5", &["acme/tools#4", "#5"]),
        ("see Acme-Co/the.repo_v2#4", &["Acme-Co/the.repo_v2#4"]),
        ("—#12", &["#12"]),
        ("#20-#21", &["#20", "#21"]),
        ("修复#12。", &["#12"]),
        ("（#12）", &["#12"]),
        ("x-acme/tools#4", &["x-acme/tools#4"]),
    ] {
        assert_eq!(shown_references(text), found, "{text}");
    }
    for text in [
        "#13076abc",
        "abc#12",
        "é#12",
        "##12",
        "#0",
        "#012",
        "#12.5",
        "#12/files",
        "#12_x",
        "&#12;",
        "https://example.com/docs#12",
        "example.com/#12",
        "github.com/acme/tools#4",
        "-acme/tools#4",
        "acme-/tools#4",
        "C#12",
        "#",
        "# 12",
        "#1234567890123",
        "v1.#12",
    ] {
        assert_eq!(shown_references(text), Vec::<&str>::new(), "{text}");
    }
    // A long run of name characters is never read whole, nor taken for an
    // owner cut short.
    let long = format!("{}/b#1 {}-acme/b#2", "a".repeat(10_000), "o".repeat(200));
    assert_eq!(shown_references(&long), Vec::<&str>::new());
    // The range bounds what is read; what is beside it still counts.
    let text = "abc#12 #13";
    assert_eq!(
        references(text, 3..text.len())
            .map(|(range, _)| &text[range])
            .collect::<Vec<_>>(),
        ["#13"]
    );
}

const REFERENCES: &str = "Fixed by #20, see (#21) and Acme/Widgets#9; #30 and #99 are issues.";

#[test]
fn a_known_reference_reads_and_opens_as_its_pull_request() {
    let text = paragraph(REFERENCES);
    let plain = text.plain();
    assert_eq!(
        &*plain,
        "Fixed by \u{2007}\u{2007}#20, see (\u{2007}\u{2007}#21) and \
             \u{2007}\u{2007}Acme/\u{2060}Widgets#9; #30 and #99 are issues."
    );
    let style =
        crate::design::markdown_settings(&cosmic::Theme::dark(), crate::design::TEXT_TRANSCRIPT)
            .style;
    let spans = text.spans(style);
    let linked = |address: &str| {
        spans
            .iter()
            .filter(|span| span.link.as_deref() == Some(address))
            .map(|span| span.text.as_ref())
            .collect::<String>()
    };
    assert_eq!(linked(OPEN), "\u{2007}\u{2007}#20");
    assert_eq!(
        linked("https://github.com/acme/widgets/pull/9"),
        "\u{2007}\u{2007}Acme/\u{2060}Widgets#9"
    );
    // Neither number is a link: no listing says it was given out.
    assert!(spans.iter().all(|span| {
        span.link.is_none() || !(span.text.contains("#30") || span.text.contains("#99"))
    }));
    let inlines = text.inlines().expect("labelled references");
    assert_eq!(
        inlines
            .glyphs
            .iter()
            .map(|(_, state)| *state)
            .collect::<Vec<_>>(),
        [
            WorktreePullRequestState::Open,
            WorktreePullRequestState::Merged,
            WorktreePullRequestState::Draft
        ]
        .map(ReferenceState::PullRequest)
    );
    assert_eq!(
        inlines.tip(inlines.glyphs[0].0).unwrap().text(),
        format!("#20 Retry stalled daemon handshakes\nOpen · {OPEN}")
    );
    // Copy gives back what the agent wrote, whole even when only part of
    // a label is selected.
    assert_eq!(copied(&text, 0..plain.len()), REFERENCES);
    let within = plain.find("#20").unwrap();
    assert_eq!(copied(&text, within + 1..within + 2), "#20");
    let within = plain.find("#9").unwrap();
    assert_eq!(copied(&text, within + 1..within + 2), "Acme/Widgets#9");
}

fn issue(number: u64, title: &str, state: IssueState) -> ConversationIssue {
    ConversationIssue {
        repository: fixture::repository("acme", "widgets"),
        number,
        title: title.into(),
        url: format!("https://github.com/acme/widgets/issues/{number}"),
        state,
        author: Some("reporter".into()),
        updated_at: "2026-11-02T00:00:00Z".into(),
        // Just read, whenever the test runs.
        observed_at_unix_ms: Some(u64::MAX),
    }
}

/// GitHub numbers issues with pull requests, so `#30` may be either: one
/// the daemon read as an issue links to the issue, with its own glyph,
/// says its state in words, and opens its card as an issue's.
#[test]
fn a_reference_to_an_issue_reads_and_opens_as_that_issue() {
    let mut list = fixture::fixture_list();
    list.issues = vec![
        issue(31, "Sidebar flickers on resize", IssueState::Open),
        issue(32, "Support Windows paths", IssueState::NotPlanned),
    ];
    let labels = Arc::new(fixture::of(&list));
    let content = super::super::markdown::Content::parse_labelled(
        "Fixed by #20; #31 and #32 are issues, #99 is unknown.",
        labels.clone(),
    );
    let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
        panic!("one paragraph");
    };
    let style =
        crate::design::markdown_settings(&cosmic::Theme::dark(), crate::design::TEXT_TRANSCRIPT)
            .style;
    let spans = text.spans(style);
    let linked = |address: &str| {
        spans
            .iter()
            .filter(|span| span.link.as_deref() == Some(address))
            .map(|span| span.text.as_ref())
            .collect::<String>()
    };
    let open_issue = "https://github.com/acme/widgets/issues/31";
    let declined = "https://github.com/acme/widgets/issues/32";
    assert_eq!(linked(open_issue), "\u{2007}\u{2007}#31");
    assert_eq!(linked(declined), "\u{2007}\u{2007}#32");
    assert!(
        spans
            .iter()
            .all(|span| span.link.is_none() || !span.text.contains("#99"))
    );
    let inlines = text.inlines().expect("labelled references");
    assert_eq!(
        inlines
            .glyphs
            .iter()
            .map(|(_, state)| *state)
            .collect::<Vec<_>>(),
        [
            ReferenceState::PullRequest(WorktreePullRequestState::Open),
            ReferenceState::Issue(IssueState::Open),
            ReferenceState::Issue(IssueState::NotPlanned),
        ]
    );
    let tip = inlines.tip(inlines.glyphs[2].0).unwrap();
    assert_eq!(
        tip.text(),
        format!("#32 Support Windows paths\nClosed as not planned · {declined}")
    );
    assert_eq!(tip.card().kind, ReferenceKind::Issue);
    let card = labels.card(tip.key(), ReferenceKind::PullRequest, declined);
    assert_eq!(
        (
            card.kind,
            card.state,
            card.address.as_str(),
            card.title.as_deref(),
            card.author.as_deref(),
        ),
        (
            ReferenceKind::Issue,
            Some(ReferenceState::Issue(IssueState::NotPlanned)),
            declined,
            Some("Support Windows paths"),
            Some("reporter"),
        )
    );
    // An issue has no checks, review or mergeability to show.
    assert!(card.status.is_empty());
    // Copy gives back what the agent wrote.
    assert_eq!(
        copied(text, 0..text.plain().len()),
        "Fixed by #20; #31 and #32 are issues, #99 is unknown."
    );
}

/// An issue's state lapses as an open pull request's does once nothing
/// keeps it current, keeping its link and title.
#[test]
fn an_issue_s_state_shows_only_while_a_recent_read_confirms_it() {
    let mut list = fixture::fixture_list();
    let mut stale = issue(31, "Sidebar flickers on resize", IssueState::Open);
    stale.observed_at_unix_ms = Some(1_000);
    list.issues = vec![stale];
    let mut inspected = Inspected::default();
    let conversation = crate::model::TerminalId::new();
    assert!(inspected.accept(conversation, &Arc::new(list), 2_000));
    assert_eq!(inspected.lapses_at(), Some(1_000 + OPEN_HOLDS_FOR_MS));
    let board = Board::default();
    let labels = board.labels(None, &inspected, &Tooled::default(), true);
    let key = PullRequestKey::from_issue_url("https://github.com/acme/widgets/issues/31").unwrap();
    let label = labels.label(&key, ReferenceKind::PullRequest);
    assert_eq!(label.glyph, Some(ReferenceState::Issue(IssueState::Open)));
    assert_eq!(label.kind, ReferenceKind::Issue);
    inspected.lapse(1_000 + OPEN_HOLDS_FOR_MS);
    let label = board
        .labels(None, &inspected, &Tooled::default(), true)
        .label(&key, ReferenceKind::PullRequest);
    assert_eq!((label.glyph, label.kind), (None, ReferenceKind::Issue));
    assert_eq!(label.title.as_deref(), Some("Sidebar flickers on resize"));
}

/// An issue's address, bare or behind words of its own, reads as a bare
/// `#31` does: the issue's glyph and number, and its title where the
/// address stands alone. One no source knows reads as its number, and
/// its card as an issue's; one whose number GitHub says is a pull
/// request reads as that pull request. Copy and Find read them as the
/// pull requests' addresses are read.
#[test]
fn an_issue_s_address_reads_and_opens_as_that_issue() {
    let mut list = fixture::fixture_list();
    list.issues = vec![issue(31, "Sidebar flickers on resize", IssueState::Open)];
    let labels = Arc::new(fixture::of(&list));
    let issue_at = |number: u64| format!("https://github.com/acme/widgets/issues/{number}");
    let source = format!(
        "Filed {}, see [the request]({}), <{}> and {}.",
        issue_at(31),
        issue_at(31),
        issue_at(77),
        issue_at(20),
    );
    let content = super::super::markdown::Content::parse_labelled(&source, labels.clone());
    let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
        panic!("one paragraph");
    };
    assert_eq!(
        &*text.plain(),
        "Filed \u{2007}\u{2007}#31\u{a0}Sidebar flickers on resize, \
             see \u{2007}\u{2007}the request, #77 and \
             \u{2007}\u{2007}#20\u{a0}Retry stalled daemon handshakes."
    );
    let inlines = text.inlines().expect("labelled links");
    assert_eq!(
        inlines
            .glyphs
            .iter()
            .map(|(_, state)| *state)
            .collect::<Vec<_>>(),
        [
            ReferenceState::Issue(IssueState::Open),
            ReferenceState::Issue(IssueState::Open),
            ReferenceState::PullRequest(WorktreePullRequestState::Open),
        ]
    );
    let tip = inlines.tip(inlines.glyphs[0].0).unwrap();
    assert_eq!(
        tip.text(),
        format!(
            "#31 Sidebar flickers on resize\nOpen issue · {}",
            issue_at(31)
        )
    );
    assert_eq!(tip.card().kind, ReferenceKind::Issue);
    // The unknown issue's label has no glyph, but still links.
    let plain = text.plain();
    let style =
        crate::design::markdown_settings(&cosmic::Theme::dark(), crate::design::TEXT_TRANSCRIPT)
            .style;
    let spans = text.spans(style);
    assert!(
        spans
            .iter()
            .any(|span| span.text.contains("#77") && span.link.as_deref() == Some(&*issue_at(77)))
    );
    let card = labels.card(
        &PullRequestKey::from_issue_url(&issue_at(77)).unwrap(),
        ReferenceKind::Issue,
        &issue_at(77),
    );
    assert_eq!(
        (card.kind, card.state, card.address.as_str()),
        (ReferenceKind::Issue, None, &*issue_at(77))
    );
    assert_eq!(
        copied(text, 0..plain.len()),
        format!(
            "Filed {}, see the request, {} and {}.",
            issue_at(31),
            issue_at(77),
            issue_at(20)
        )
    );
    assert_eq!(
        rendition(&source, &labels).as_deref(),
        Some(&*format!(
            "Filed #31\u{a0}Sidebar flickers on resize, see [the request]({}), \
                 <#77> and #20\u{a0}Retry stalled daemon handshakes.",
            issue_at(31)
        ))
    );
    // A change to what is known of any of them draws the message again.
    let numbers = named(&source)
        .into_iter()
        .filter_map(|named| match named {
            Named::Link(key) => Some(key.number),
            Named::Reference(_) => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(numbers, [31, 77, 20]);
}

#[test]
fn a_qualified_reference_to_the_chats_own_repository_keeps_its_spelling() {
    let text = paragraph("Landed as Acme/Widgets#21.");
    assert_eq!(
        &*text.plain(),
        "Landed as \u{2007}\u{2007}Acme/\u{2060}Widgets#21."
    );
    assert_eq!(
        copied(&text, 0..text.plain().len()),
        "Landed as Acme/Widgets#21."
    );
}

/// The fixture's labels, whose conversation also named pull requests in
/// other repositories, `octo/stats#20` among them unless `titled` is
/// `None`.
fn with_elsewhere(titled: Option<Option<&str>>) -> Labels {
    let mut list = fixture_list();
    if let Some(title) = titled {
        list.pull_requests.push(row(
            "octo",
            "stats",
            20,
            title.map(|title| (title, PullRequestState::Merged, false)),
        ));
    }
    list.pull_requests.push(row(
        "octo",
        "stats",
        7,
        Some(("Count co-authored commits", PullRequestState::Open, false)),
    ));
    fixture::of(&list)
}

fn shown(markdown: &str, labels: Labels) -> String {
    let content = super::super::markdown::Content::parse_labelled(markdown, Arc::new(labels));
    let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
        panic!("one paragraph: {:?}", content.items().len());
    };
    text.plain().to_string()
}

const OWN_20: &str = "\u{2007}\u{2007}#20";

#[test]
fn a_bare_number_in_a_message_only_about_its_own_repository_reads_there() {
    const OWN_21: &str = "\u{2007}\u{2007}#21";
    for (source, after) in [
        ("Fixed by #20.", ".".to_owned()),
        (
            "Fixed by #20, after Acme/Widgets#21.",
            ", after \u{2007}\u{2007}Acme/\u{2060}Widgets#21.".to_owned(),
        ),
        (
            "Fixed by #20, after https://github.com/acme/widgets/pull/21.",
            format!(", after {OWN_21}\u{a0}Trim sidebar row padding."),
        ),
        // Neither a page of another repository nor another tool's `-R`
        // says anything of a number.
        (
            "Fixed by #20, see https://github.com/octo/stats/blob/main/README.md",
            ", see https://github.com/octo/stats/blob/main/README.md".to_owned(),
        ),
        (
            "Fixed by #20, as `ls -R octo/stats` shows.",
            ", as ls -R octo/stats shows.".to_owned(),
        ),
    ] {
        assert_eq!(
            shown(source, fixture()),
            format!("Fixed by {OWN_20}{after}"),
            "{source}"
        );
    }
}

#[test]
fn a_bare_number_the_message_names_in_another_repository_reads_there() {
    // The chat's repository has a #20 too, which must not be shown.
    for source in [
        "octo/stats#20 started it, and #20 still says so.",
        "https://github.com/octo/stats/pull/20 started it, and #20 still says so.",
        "https://github.com/octo/stats/issues/20 started it, and #20 still says so.",
        "`gh api repos/octo/stats/pulls/20` started it, and #20 still says so.",
    ] {
        let plain = shown(source, with_elsewhere(Some(Some("Drop the author filter"))));
        assert!(
            plain.ends_with("started it, and \u{2007}\u{2007}octo/\u{2060}stats#20 still says so."),
            "{source}: {plain}"
        );
        // Unknown there, it stays as written rather than reading as the
        // chat's own #20.
        let plain = shown(source, fixture());
        assert!(
            plain.ends_with("started it, and #20 still says so."),
            "{source}: {plain}"
        );
    }
    // Another repository named by another of its numbers, or as `gh`'s
    // `-R` or API path, leaves a bare number ambiguous, however well the
    // window knows that repository's pull request by it.
    for source in [
        "octo/stats#5 led to #20.",
        "Ran `gh pr view 5 -R octo/stats` before #20.",
        "Ran `gh api repos/octo/stats/commits` before #20.",
    ] {
        let plain = shown(source, on_the_board());
        assert!(plain.ends_with("#20."), "{source}: {plain}");
        assert!(!plain.contains("Twenty"), "{source}: {plain}");
    }
    // A directory of that name is not a repository.
    assert_eq!(
        shown("See ~/src/ repos/octo/stats and #20.", fixture()),
        format!("See ~/src/ repos/octo/stats and {OWN_20}.")
    );
    // Text before an address need not be ASCII.
    for (text, numbered) in [
        ("参见https://github.com/octo/stats/pull/20 与 #20", 1),
        ("（https://github.com/octo/stats/pull/20）#20", 1),
        ("参见github.com/octo/stats/pull/20 与 #20", 0),
    ] {
        assert_eq!(Scope::of(text, false).numbered.len(), numbered, "{text}");
    }
}

#[test]
fn a_bare_number_the_conversation_named_in_another_repository_reads_there() {
    // The conversation's tool calls named octo/stats#20, as a `gh pr view
    // 20 -R octo/stats` does, though this message names no repository.
    let plain = shown(
        "As #20's own caveats say.",
        with_elsewhere(Some(Some("Drop the author filter"))),
    );
    assert_eq!(
        plain,
        "As \u{2007}\u{2007}octo/\u{2060}stats#20's own caveats say."
    );
    // Named there but not read from GitHub, it stays as written.
    assert_eq!(
        shown("As #20's own caveats say.", with_elsewhere(Some(None))),
        "As #20's own caveats say."
    );
    // A number it named only in the chat's own repository reads there.
    assert_eq!(
        shown("As #21 says.", with_elsewhere(Some(None))),
        "As \u{2007}\u{2007}#21 says."
    );
    // A pull request of the chat's own that the conversation worked on is
    // as likely meant as the other repository's, so neither is shown.
    let mut list = fixture_list();
    list.pull_requests[0].relation = crate::work::Relation::Created;
    list.pull_requests.push(row(
        "octo",
        "stats",
        20,
        Some(("Drop the author filter", PullRequestState::Merged, false)),
    ));
    assert_eq!(
        shown("As #20's own caveats say.", fixture::of(&list)),
        "As #20's own caveats say."
    );
    // One it worked on and nothing else names reads as its own.
    list.pull_requests.pop();
    assert_eq!(
        shown("As #20 says.", fixture::of(&list)),
        format!("As {OWN_20} says.")
    );
    // A message pointing at a repository the conversation never named
    // this number in leaves it ambiguous.
    assert_eq!(
        shown(
            "Ran `gh api repos/acme/tools/commits`; #20 says so.",
            with_elsewhere(Some(Some("Drop the author filter")))
        ),
        "Ran gh api repos/acme/tools/commits; #20 says so."
    );
    // One it did name the number in agrees with it.
    assert!(
        shown(
            "Ran `gh api repos/octo/stats/commits`; #20 says so.",
            with_elsewhere(Some(Some("Drop the author filter")))
        )
        .contains("\u{2007}\u{2007}octo/\u{2060}stats#20 says")
    );
    // What the message itself names comes first.
    assert_eq!(
        shown(
            "Acme/Widgets#20 is it: #20 retries.",
            with_elsewhere(Some(Some("Drop the author filter")))
        ),
        format!("\u{2007}\u{2007}Acme/\u{2060}Widgets#20 is it: {OWN_20} retries.")
    );
}

/// The fixture's labels, with a project of the window listing
/// `octo/stats#20` and `acme/tools#20`, which the conversation never named.
fn on_the_board() -> Labels {
    let fact = |owner: &str, name: &str| {
        let address = format!("https://github.com/{owner}/{name}/pull/20");
        (
            Id::of(&key(&address)),
            Fact {
                title: format!("Twenty in {name}"),
                glyph: Some(ReferenceState::PullRequest(WorktreePullRequestState::Open)),
                kind: ReferenceKind::PullRequest,
                address: Arc::from(address),
                details: card::Details::default(),
            },
        )
    };
    let facts = Facts(
        [fact("octo", "stats"), fact("acme", "tools")]
            .into_iter()
            .collect(),
    );
    Labels {
        board: Arc::new([Arc::new(facts)]),
        ..fixture()
    }
}

/// A shell command the chat ran, `id` among its items, that exited with
/// `exit` once it settled.
fn ran(
    id: &str,
    command: &str,
    output: &str,
    status: crate::chat::ToolStatus,
    exit: Option<i32>,
) -> Arc<crate::chat::Item> {
    Arc::new(crate::chat::Item {
        started_at: None,
        id: id.into(),
        role: crate::chat::Role::Assistant,
        content: crate::chat::ItemContent::Command {
            label: String::new(),
            command: command.into(),
            working_directory: String::new(),
            action: crate::chat::CommandAction::Run,
            status,
            exit_code: exit,
            duration_ms: None,
            output: output.into(),
        },
        at: None,
    })
}

/// A settled command that succeeded.
fn succeeded(id: &str, command: &str) -> Arc<crate::chat::Item> {
    ran(id, command, "", crate::chat::ToolStatus::Succeeded, Some(0))
}

fn snapshot(items: &[Arc<crate::chat::Item>]) -> crate::chat::Snapshot {
    crate::chat::Snapshot {
        items: items.to_vec(),
        ..Default::default()
    }
}

fn conversation(n: u128) -> crate::model::TerminalId {
    crate::model::TerminalId::from_uuid(uuid::Uuid::from_u128(n))
}

/// [`on_the_board`]'s labels, with what `tooled`'s calls named.
fn tooled_on_the_board(tooled: &Tooled) -> Labels {
    let labels = on_the_board();
    let own = labels.repository.as_ref();
    Labels {
        tooled: tooled.numbered(own, &tooled.used(None, own, |_| None)),
        ..labels
    }
}

const THERE_20: &str = "As \u{2007}\u{2007}octo/\u{2060}stats#20 says.";

fn shown_20(tooled: &Tooled) -> String {
    shown("As #20 says.", tooled_on_the_board(tooled))
}

#[test]
fn a_bare_number_a_tool_call_named_in_another_repository_reads_there_before_the_inspector_lists_it()
{
    use crate::chat::ToolStatus::{Running, Succeeded, Waiting};
    let mut tooled = Tooled::default();
    let none = snapshot(&[]);
    let viewing = snapshot(&[ran(
        "view",
        "gh pr view 20 -R octo/stats",
        "",
        Running,
        None,
    )]);
    assert!(!tooled.observe(conversation(1), &none, &viewing));
    // One still running, or waiting, says nothing yet.
    assert_eq!(shown_20(&tooled), format!("As {OWN_20} says."));
    let waiting = snapshot(&[ran(
        "view",
        "gh pr view 20 -R octo/stats",
        "",
        Waiting,
        None,
    )]);
    assert!(!tooled.observe(conversation(1), &viewing, &waiting));
    let viewed = snapshot(&[ran(
        "view",
        "gh pr view 20 -R octo/stats",
        "title:\tDrop the author filter",
        Succeeded,
        Some(0),
    )]);
    assert!(tooled.observe(conversation(1), &waiting, &viewed));
    assert_eq!(tooled.revision(), 1);
    assert_eq!(shown_20(&tooled), THERE_20);
    assert!(
        !on_the_board().reads_alike(
            &tooled_on_the_board(&tooled),
            &Named::Reference(Reference {
                repository: None,
                number: 20,
            })
        ),
        "so a message showing #20 relabels"
    );
    // What it named stays named once the chat lets the call go, and calls
    // it has read, or that name nothing new, change nothing.
    let later = snapshot(&[succeeded("ls", "ls")]);
    assert!(!tooled.observe(conversation(1), &viewed, &viewed));
    assert!(!tooled.observe(conversation(1), &viewed, &later));
    assert_eq!(tooled.revision(), 1);
    assert_eq!(shown_20(&tooled), THERE_20);
    // Another conversation's calls start afresh.
    assert!(tooled.observe(conversation(2), &later, &later));
    assert_eq!(tooled.revision(), 2);
    assert_eq!(shown_20(&tooled), format!("As {OWN_20} says."));
}

#[test]
fn a_tool_call_only_mentioning_the_chats_own_pull_request_leaves_a_bare_number_elsewhere() {
    let mut tooled = Tooled::default();
    let viewed = [
        succeeded("there", "gh pr view 20 -R octo/stats"),
        succeeded("own", "gh pr view 20 -R acme/widgets"),
    ];
    assert!(tooled.observe(conversation(1), &snapshot(&[]), &snapshot(&viewed)));
    assert_eq!(shown_20(&tooled), THERE_20);
    // Work on the chat's own makes it as likely meant, so neither is
    // shown, whether the call names the repository or only the number.
    for work in [
        "gh pr checkout 20 -R acme/widgets",
        "gh pr merge 20 --squash",
    ] {
        let mut worked = Tooled::default();
        let items = [viewed.as_slice(), &[succeeded("work", work)]].concat();
        assert!(worked.observe(conversation(1), &snapshot(&[]), &snapshot(&items)));
        assert_eq!(shown_20(&worked), "As #20 says.", "{work}");
    }
}

/// `gh` reads a number in the repository it runs in, which needn't be the
/// chat's.
#[test]
fn a_number_a_tool_call_used_in_another_checkout_is_not_the_chats_own() {
    let (widgets, stats) = (ProjectId::new(), ProjectId::new());
    let projects = [("widgets", widgets), ("stats", stats)].map(|(name, project)| {
        SidebarProject::new(
            project,
            crate::repository::RepositoryId(project.as_uuid()),
            name.into(),
            format!("/w/{name}").into(),
            Vec::new(),
            listing(name, project, &[(20, WorktreePullRequestState::Open)]),
        )
    });
    let keys = [
        (widgets, repository("acme", "widgets")),
        (stats, repository("acme", "stats")),
    ];
    let mut board = Board::default();
    let key_of = |project: ProjectId| {
        keys.iter()
            .find(|(listed, _)| *listed == project)
            .map(|(_, key)| key)
    };
    assert!(board.refresh(&projects, key_of, just_polled, 0));
    // The repository `#20` is in, in a chat of widgets that ran `commands`,
    // each in its directory, on a device whose home is `home`.
    let meant_from =
        |home: Option<&Path>, commands: &[(&str, &str)], inspected: &Inspected, watched: bool| {
            let items = commands
                .iter()
                .enumerate()
                .map(|(index, &(directory, command))| {
                    let mut item = succeeded(&index.to_string(), command);
                    if let crate::chat::ItemContent::Command {
                        working_directory, ..
                    } = &mut Arc::make_mut(&mut item).content
                    {
                        *working_directory = directory.into();
                    }
                    item
                })
                .collect::<Vec<_>>();
            let mut tooled = Tooled::default();
            assert!(tooled.observe(conversation(1), &snapshot(&[]), &snapshot(&items)));
            tooled.locate(home, |directory| {
                [
                    ("/w/widgets", widgets),
                    ("/w/stats", stats),
                    ("/home/device/stats", stats),
                ]
                .into_iter()
                .find(|(root, _)| directory.starts_with(root))
                .map(|(_, project)| project)
            });
            let reference = Reference {
                repository: None,
                number: 20,
            };
            board
                .labels(Some(widgets), inspected, &tooled, watched)
                .resolve(&reference, &Scope::default())
                .map(|(key, _)| key.repository.name)
        };
    let device = Some(Path::new("/home/device"));
    let meant = |commands: &[(&str, &str)], inspected: &Inspected, watched: bool| {
        meant_from(device, commands, inspected, watched)
    };
    let unlisted = Inspected::default();
    let named = ("/w/widgets", "gh pr view 20 -R acme/stats");
    let merge = "gh pr merge 20 --squash";
    let went = ("/w/widgets", "cd ../stats && gh pr merge 20 --squash");
    let looked = ("/w/widgets", "cd ../stats && gh pr view 20");
    let from_home = ("/w/widgets", "cd ~/stats && gh pr view 20");
    let stats_20 = Some("stats".to_owned());
    // It ran there, wherever the call says so, and whether or not another
    // call named that repository.
    for calls in [
        [named, went].as_slice(),
        &[named, ("/w/stats", merge)],
        &[went],
        &[looked],
        &[from_home],
        // Only looking at the chat's own says nothing.
        &[looked, ("/w/widgets", "gh pr view 20")],
    ] {
        assert_eq!(meant(calls, &unlisted, false), stats_20, "{calls:?}");
    }
    // Until the device says where its home is, that says nothing either.
    assert_eq!(
        meant_from(None, &[from_home], &unlisted, false),
        Some("widgets".to_owned())
    );
    // In a checkout of no project it says nothing.
    let unknown = [named, ("/w/clone", merge)];
    assert_eq!(meant(&unknown, &unlisted, false), stats_20);
    // In the chat's own project it makes that one as likely meant, until the
    // daemon, which knows where the command ran, lists only the other.
    let own = [named, ("/w/widgets/src", merge)];
    assert_eq!(meant(&own, &unlisted, false), None);
    let mut list = fixture_list();
    list.pull_requests = vec![row(
        "acme",
        "stats",
        20,
        Some(("Change 20", PullRequestState::Open, false)),
    )];
    let mut listed = Inspected::default();
    listed.accept(CONVERSATION, &Arc::new(list), 0);
    assert_eq!(meant(&own, &listed, true), stats_20);
    // A list nothing keeps current may be from before the call.
    assert_eq!(meant(&own, &listed, false), None);
}

#[test]
fn a_tool_call_is_read_as_the_daemon_reads_it() {
    use crate::chat::ToolStatus::{Failed, Succeeded};
    let ambiguous = |item: Arc<crate::chat::Item>| {
        let mut tooled = Tooled::default();
        let items = [succeeded("there", "gh pr view 20 -R octo/stats"), item];
        tooled.observe(conversation(1), &snapshot(&[]), &snapshot(&items));
        shown_20(&tooled) != THERE_20
    };
    let checkout = "gh pr checkout 20 -R acme/widgets";
    assert!(ambiguous(ran("own", checkout, "", Succeeded, Some(0))));
    // A command that failed did no work, whatever status it ended with.
    assert!(!ambiguous(ran("own", checkout, "", Succeeded, Some(1))));
    assert!(!ambiguous(ran("own", checkout, "", Failed, None)));
    // A read or search names files, not work.
    let mut read = succeeded("read", "gh pr view 20 -R octo/stats");
    if let crate::chat::ItemContent::Command { action, .. } = &mut Arc::make_mut(&mut read).content
    {
        *action = crate::chat::CommandAction::Search;
    }
    let mut tooled = Tooled::default();
    assert!(!tooled.observe(conversation(1), &snapshot(&[]), &snapshot(&[read])));
}

#[test]
fn a_call_that_comes_again_in_full_is_read_again() {
    use crate::chat::ToolStatus::Succeeded;
    let mut tooled = Tooled::default();
    let excerpt = snapshot(&[ran("create", "gh pr create --fill", "", Succeeded, Some(0))]);
    assert!(!tooled.observe(conversation(1), &snapshot(&[]), &excerpt));
    let whole = snapshot(&[ran(
        "create",
        "gh pr create --fill",
        "https://github.com/octo/stats/pull/20\n",
        Succeeded,
        Some(0),
    )]);
    assert!(tooled.observe(conversation(1), &excerpt, &whole));
    assert_eq!(shown_20(&tooled), THERE_20);
    // Returning to the excerpt adds no signals and keeps the discovered PR.
    assert!(!tooled.observe(conversation(1), &whole, &excerpt));
    assert_eq!(shown_20(&tooled), THERE_20);
}

#[test]
fn a_replaced_tool_result_of_the_same_length_is_read_again() {
    let result = |output: &str| {
        snapshot(&[Arc::new(crate::chat::Item {
            started_at: None,
            id: "create".into(),
            role: crate::chat::Role::Assistant,
            content: crate::chat::ItemContent::Tool {
                name: "create_pull_request".into(),
                input: String::new(),
                output: output.into(),
                status: crate::chat::ToolStatus::Succeeded,
            },
            at: None,
        })])
    };
    let first = "https://github.com/octo/stats/pull/20";
    let second = "https://github.com/octo/stats/pull/21";
    assert_eq!(first.len(), second.len());
    let before = result(first);
    let after = result(second);
    let mut tooled = Tooled::default();
    assert!(tooled.observe(conversation(1), &snapshot(&[]), &before));
    assert!(tooled.observe(conversation(1), &before, &after));
    let stats = Repository::of(&GitHubRepoKey::new("github.com", None, "octo", "stats").unwrap());
    assert_eq!(tooled.numbered.get(20), std::slice::from_ref(&stats));
    assert_eq!(tooled.numbered.get(21), &[stats]);
    assert_eq!(tooled.revision(), 2);
}

#[test]
fn paging_bounds_memoized_rows_and_keeps_the_pull_requests_they_named() {
    let mut tooled = Tooled::default();
    let named = succeeded("view", "gh pr view 20 -R octo/stats");
    let first = Arc::downgrade(&named);
    let mut previous = snapshot(&[named]);
    assert!(tooled.observe(conversation(1), &snapshot(&[]), &previous));

    const PAGE_ROWS: usize = 128;
    for page in 0..(2 * TOOL_SCAN_CACHE_ROWS / PAGE_ROWS) {
        let items = (0..PAGE_ROWS)
            .map(|row| succeeded(&format!("{page}:{row}"), "ls"))
            .collect::<Vec<_>>();
        let next = snapshot(&items);
        assert!(!tooled.observe(conversation(1), &previous, &next));
        assert!(tooled.read.len() <= TOOL_SCAN_CACHE_ROWS);
        assert_eq!(tooled.read.len(), tooled.read_order.len());
        previous = next;
        assert!(first.upgrade().is_none());
    }

    assert!(!tooled.read.contains(&(first.as_ptr() as usize)));
    let revisited = snapshot(&[succeeded("view", "gh pr view 20 -R octo/stats")]);
    assert!(!tooled.observe(conversation(1), &previous, &revisited));
    assert_eq!(tooled.revision(), 1);
    assert_eq!(shown_20(&tooled), THERE_20);
}

#[test]
fn an_agents_tool_calls_name_what_the_conversations_bare_numbers_mean() {
    let agent = |items: &[Arc<crate::chat::Item>]| crate::chat::Subagent {
        id: "explore".into(),
        kind: "Explore".into(),
        description: String::new(),
        status: crate::chat::ToolStatus::Running,
        model: None,
        waiting: false,
        detail: String::new(),
        background: false,
        items: items.to_vec(),
    };
    let mut tooled = Tooled::default();
    let mut exploring = snapshot(&[]);
    exploring.subagents = vec![agent(&[])];
    assert!(!tooled.observe(conversation(1), &snapshot(&[]), &exploring));
    let mut explored = snapshot(&[]);
    explored.subagents = vec![agent(&[succeeded("view", "gh pr view 20 -R octo/stats")])];
    assert!(tooled.observe(conversation(1), &exploring, &explored));
    assert_eq!(shown_20(&tooled), THERE_20);
}

#[test]
fn a_bare_number_named_in_several_repositories_stays_as_written() {
    let labels = on_the_board;
    for source in [
        "octo/stats#20 and Acme/Widgets#20 differ; #20 is the one.",
        "octo/stats#20 and acme/tools#20 differ; #20 is the one.",
        // Two other repositories, neither naming this number.
        "octo/stats#5 and acme/tools#6 differ; #20 is the one.",
        // The chat's repository and another, neither naming this number.
        "octo/stats#5 and Acme/Widgets#6 differ; #20 is the one.",
    ] {
        let plain = shown(source, labels());
        assert!(plain.ends_with("; #20 is the one."), "{source}: {plain}");
    }
    // The conversation named the number in two other repositories.
    let mut list = fixture_list();
    for (owner, name) in [("octo", "stats"), ("octo", "graphs")] {
        list.pull_requests.push(row(
            owner,
            name,
            20,
            Some(("Another twenty", PullRequestState::Open, false)),
        ));
    }
    assert_eq!(shown("As #20 says.", fixture::of(&list)), "As #20 says.");
}

#[test]
fn a_scope_counts_only_what_has_ended_while_the_message_grows() {
    let scope = |text: &str, growing: bool| {
        let scope = Scope::of(text, growing);
        (scope.repositories.len(), scope.numbered.len())
    };
    assert_eq!(scope("#1 and octo/stats#2", true), (0, 0));
    assert_eq!(scope("#1 and octo/stats#2", false), (1, 1));
    assert_eq!(scope("#1 and octo/stats#2 ", true), (1, 1));
    assert_eq!(
        scope("#1, https://github.com/octo/stats/pull/3", true),
        (0, 0)
    );
    assert_eq!(
        scope("#1, https://github.com/octo/stats/pull/3.", true),
        (1, 1)
    );
    assert_eq!(scope("#1, `gh pr view 3 -R octo/stats`", true), (1, 0));
    assert_eq!(scope("#1, `gh pr view 3 --repo=octo/stats`", false), (1, 0));
    assert_eq!(
        scope("#1, `gh pr view 3 -R github.com/octo/stats`", false),
        (1, 0)
    );
    // Nothing reads by a scope without a `#`.
    assert_eq!(
        scope("octo/stats https://github.com/octo/stats/pull/3", false),
        (0, 0)
    );
}

#[test]
fn a_message_that_goes_on_to_name_another_repository_is_parsed_again() {
    let labels = Arc::new(with_elsewhere(None));
    let start = "#20 retries.\n\n";
    let mut content = super::super::markdown::Content::parse_scoped(
        start,
        labels.clone(),
        Arc::new(Scope::of(start, true)),
    );
    assert!(!content.rescope(start, true));
    let body = format!("{start}octo/stats#5 led to it. ");
    assert!(
        content.rescope(&body, true),
        "#20 no longer means the chat's own"
    );
    // Naming the chat's own repository changes nothing it shows.
    let mut content = super::super::markdown::Content::parse_scoped(
        start,
        labels,
        Arc::new(Scope::of(start, true)),
    );
    assert!(!content.rescope(&format!("{start}Acme/Widgets#21 too. "), true));
}

#[test]
fn a_growing_message_reads_its_scope_again_only_when_it_may_have_changed() {
    let labels = Arc::new(with_elsewhere(None));
    let mut body = String::from("#20 retries, and");
    let scope = Arc::new(Scope::of(&body, true));
    let mut content = super::super::markdown::Content::parse_scoped(&body, labels, scope);
    assert!(!content.rescope(&body, true));
    // Words that cannot name a repository leave the scope as it was.
    for word in [" then", " it", " stops"] {
        body.push_str(word);
        assert!(!content.rescope(&body, true));
    }
    assert!(content.scope().repositories.is_empty());
    // A name split across appends counts once it has ended.
    body.push_str(" octo/st");
    assert!(!content.rescope(&body, true));
    body.push_str("ats#5");
    assert!(!content.rescope(&body, true), "not ended yet");
    body.push_str(" led to it.");
    assert!(content.rescope(&body, true));
    assert_eq!(content.scope().repositories.len(), 1);
    // Pathological lines of flags cost a bounded look back each.
    let flags = "x -R a/b repos/a/b ".repeat(20_000) + "#1";
    assert!(Scope::of(&flags, false).repositories.is_empty());
}

#[test]
fn streaming_in_an_open_fence_keeps_the_count_and_reads_repository_hints() {
    let mut body = String::from("Root cause #1.\n\n```sh\n");
    let mut content = super::super::markdown::Content::parse_labelled(&body, Arc::default());
    assert!(!content.rescope(&body, true));

    let inside = "#2 is a comment\n# octo/stats#20 is the upstream PR\n";
    body.push_str(inside);
    assert!(!content.rescope(&body, true));
    assert_eq!(content.scope().counted, 0);
    assert_eq!(content.scope().numbering(20).count(), 1);
    content.push_str(inside);

    body.push_str("```\n\nRoot cause #2.");
    assert!(!content.rescope(&body, true));
    assert_eq!(content.scope().counted, 2);
}

#[test]
fn a_bare_number_relabels_when_what_it_may_mean_elsewhere_changes() {
    let bare = Named::Reference(Reference {
        repository: None,
        number: 20,
    });
    let unnamed = fixture();
    let named_there = with_elsewhere(Some(None));
    let known_there = with_elsewhere(Some(Some("Drop the author filter")));
    assert!(!unnamed.reads_alike(&named_there, &bare));
    assert!(!named_there.reads_alike(&known_there, &bare));
    assert!(known_there.reads_alike(&known_there, &bare));
    // What the message names it in, its links name too.
    assert!(
        named("https://github.com/octo/stats/pull/20 led to #20.").contains(&Named::Reference(
            Reference {
                repository: Some(("octo".into(), "stats".into())),
                number: 20,
            }
        ))
    );
    // Find reads it as shown.
    assert_eq!(
        rendition("As #20 says.", &known_there).as_deref(),
        Some("As octo/stats#20 says.")
    );
    assert_eq!(
        rendition("octo/stats#5, then #20.", &unnamed).as_deref(),
        None
    );
}

#[test]
fn a_reference_keeps_the_authors_words_and_tips_its_title() {
    for source in [
        "#20: Retry stalled daemon handshakes, landed.",
        "See #20 (retry stalled daemon handshakes).",
        "#20 retries now.",
        "**Root cause #20 (offline coverage):** it drops rows.",
    ] {
        let text = paragraph(source);
        let plain = text.plain();
        assert!(!plain.contains('\u{a0}'), "{source}: {plain:?}");
        assert_eq!(
            plain.matches("Retry stalled").count(),
            source.matches("Retry stalled").count()
        );
        let inlines = text.inlines().unwrap();
        // The tip names it in full.
        assert_eq!(
            inlines.tip(inlines.glyphs[0].0).unwrap().text(),
            format!("#20 Retry stalled daemon handshakes\nOpen · {OPEN}")
        );
        assert_eq!(copied(&text, 0..plain.len()), source.replace("**", ""));
    }
}

#[test]
fn a_count_of_the_messages_own_points_stays_as_written() {
    let mut list = fixture_list();
    for number in 1..=3 {
        list.pull_requests.push(row(
            "acme",
            "widgets",
            number,
            Some(("Early work", PullRequestState::Merged, false)),
        ));
    }
    let labels = || fixture::of(&list);
    // The `#1`, `#2`, `#3` that number a reply's points, wherever its
    // paragraphs put them, name none of the repository's first pull
    // requests; a number past the count, or one in a repository, still does.
    let source = "**Root cause #2 (calibration):** mixing drops it.\n\n\
            **Root cause #1 (coverage bias):** see #20 and acme/widgets#21.\n\n\
            **Root cause #3 (swap guard):** fine.";
    let content = super::super::markdown::Content::parse_labelled(source, Arc::new(labels()));
    let paragraphs = content
        .items()
        .iter()
        .map(|item| match item {
            super::super::markdown::Item::Paragraph(text) => text.plain().to_string(),
            _ => panic!("paragraphs"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        paragraphs,
        [
            "Root cause #2 (calibration): mixing drops it.",
            "Root cause #1 (coverage bias): see \u{2007}\u{2007}#20 and \u{2007}\u{2007}acme/\u{2060}widgets#21.",
            "Root cause #3 (swap guard): fine.",
        ]
    );
    assert_eq!(rendition(source, &labels()), None);
    // A `#2` with no `#1` before it in the count is a pull request.
    assert_eq!(
        &*shown("Fixed by #2 and #3.", labels()),
        "Fixed by \u{2007}\u{2007}#2 and \u{2007}\u{2007}#3."
    );
    // A rank is a count's start.
    assert_eq!(
        &*shown("The #1 risk is #2.", labels()),
        "The #1 risk is #2."
    );
    // A `#1` alone may be the first pull request.
    assert_eq!(
        &*shown("Merged #1, then #3.", labels()),
        "Merged \u{2007}\u{2007}#1, then \u{2007}\u{2007}#3."
    );
    // A number the message names with its address is that pull request.
    assert_eq!(
        &*shown(
            "Root cause #1 and #2 (https://github.com/acme/widgets/pull/2).",
            labels()
        ),
        "Root cause #1 and \u{2007}\u{2007}#2."
    );
    // While a reply streams, a `#2` that may yet grow counts already.
    assert_eq!(Scope::of("Root cause #1, then #2", true).counted, 2);
    assert_eq!(Scope::of("Root cause #1, then #23", true).counted, 0);
    assert_eq!(
        &*shown("Merged PRs #1 and #2; use `#3` as a placeholder.", labels()),
        "Merged PRs \u{2007}\u{2007}#1 and \u{2007}\u{2007}#2; use #3 as a placeholder."
    );
    assert_eq!(
        &*shown("See #1; format this as `#2`.", labels()),
        "See \u{2007}\u{2007}#1; format this as #2."
    );
    assert_eq!(
        &*shown("See #1 and [step #2](https://example.com).", labels()),
        "See \u{2007}\u{2007}#1 and step #2."
    );
    let start = "See #1.\n\nUse `#2 as a placeholder in this example";
    let mut content = super::super::markdown::Content::parse_labelled(start, Arc::new(labels()));
    assert!(!content.rescope(start, true));
    assert!(content.rescope(&format!("{start}`."), true));
}

#[test]
fn a_pull_request_named_twice_in_a_row_reads_once() {
    // The first naming says how the label reads.
    let titled = fixture().label(&key(OPEN), ReferenceKind::PullRequest).text;
    for (before, twice, after, label) in [
        (
            "I opened PR ",
            format!("#20 ({OPEN})"),
            " for review.",
            "#20",
        ),
        ("See ", format!("{OPEN} (#20)"), ".", &*titled),
        (
            "See ",
            format!("acme/widgets#20 ({OPEN})"),
            ".",
            "acme/widgets#20",
        ),
    ] {
        let source = format!("{before}{twice}{after}");
        let text = paragraph(&source);
        assert_eq!(
            &*text.plain(),
            format!(
                "{before}{GLYPH_SPACE}{}{after}",
                label.replace('/', "/\u{2060}")
            ),
            "{source}"
        );
        assert_eq!(copied(&text, 0..text.plain().len()), source);
        assert_eq!(
            rendition(&source, &fixture()),
            Some(format!("{before}{label}{after}")),
            "{source}"
        );
    }
    // Another pull request, or words between, are the sentence's own.
    for source in [
        format!("#21 ({OPEN})"),
        format!("#20 (see {OPEN})"),
        format!("#20 ({OPEN} and more)"),
        format!("#20, and {OPEN}"),
        // So are other punctuation, lines and styles.
        format!("#20: {OPEN}"),
        format!("#20 {OPEN}"),
        format!("#20  \n({OPEN})"),
        format!("~~#20~~ ({OPEN})"),
        format!("**#20** ({OPEN})"),
    ] {
        let text = paragraph(&source);
        assert_eq!(text.inlines().unwrap().glyphs.len(), 2, "{source}");
        // Copying leaves out markup that is not shown.
        let written = source
            .replace("  \n", "\n")
            .replace("~~", "")
            .replace("**", "");
        assert_eq!(copied(&text, 0..text.plain().len()), written);
    }
}

#[test]
fn a_pull_request_named_again_past_a_wrapped_line_reads_once() {
    let source = format!("See #20\n({OPEN}).");
    let label = "#20";
    assert_eq!(
        &*paragraph(&source).plain(),
        format!("See {GLYPH_SPACE}{label}.")
    );
    assert_eq!(
        rendition(&source, &fixture()),
        Some(format!("See {label}."))
    );
}

#[test]
fn a_reference_in_a_heading_reads_as_a_link_in_one_does() {
    let content =
        super::super::markdown::Content::parse_labelled("## Follow-up to #20", Arc::new(fixture()));
    let [super::super::markdown::Item::Heading(_, text)] = content.items() else {
        panic!("one heading");
    };
    assert!(
        text.plain().ends_with("\u{2007}\u{2007}#20"),
        "{:?}",
        text.plain()
    );
}

/// Every reference in a run of them links, however it is joined to its
/// neighbours: a list item's opening `#N:`, commas, `and`, parentheses
/// and emphasis, once the window knows each pull request.
#[test]
fn every_reference_in_a_list_of_runs_links() {
    let numbers = [
        9936, 12099, 13089, 13738, 13862, 14425, 14563, 14916, 14918, 15124, 15637, 16001, 16002,
        16003, 16004,
    ];
    let mut list = fixture_list();
    list.pull_requests = numbers
        .iter()
        .map(|&number| {
            row(
                "acme",
                "widgets",
                number,
                Some(("A pull request", PullRequestState::Open, false)),
            )
        })
        .collect();
    let content = super::super::markdown::Content::parse_labelled(
        "**5. Candidates to close or retire**\n\
             - #13089: it's stacked on `mbx/pr-09-session-import`, whose PR (#9936) was closed, so it's orphaned.\n\
             - #12099, #13738, #13862, #14425, #14563, #15124 and #15637 are old, conflicting and unreviewed.\n\
             - #14916 and #14918 (the post-quantum PRs) carry `keep-rebased`.\n\
             - **#16001**: then #16002 or #16003; also #16004.",
        Arc::new(fixture::of(&list)),
    );
    let [_, super::super::markdown::Item::List { bullets, .. }] = content.items() else {
        panic!("a paragraph and a list: {:?}", content.items().len());
    };
    let style =
        crate::design::markdown_settings(&cosmic::Theme::dark(), crate::design::TEXT_TRANSCRIPT)
            .style;
    let mut linked = Vec::new();
    for bullet in bullets {
        let super::super::markdown::Bullet::Point { items } = bullet else {
            panic!("a bullet point");
        };
        let [super::super::markdown::Item::Paragraph(text)] = items.as_slice() else {
            panic!("one paragraph per bullet");
        };
        let mut shown = std::collections::BTreeMap::<u64, String>::new();
        for span in text.spans(style).iter() {
            if let Some(link) = span.link.as_deref() {
                let number = link.rsplit('/').next().unwrap().parse().unwrap();
                shown.entry(number).or_default().push_str(&span.text);
            }
        }
        for (number, text) in shown {
            // The glyph's room, then the number as written.
            assert_eq!(text, format!("{GLYPH_SPACE}#{number}"));
            linked.push(number);
        }
    }
    linked.sort_unstable();
    assert_eq!(linked, numbers);
}

#[test]
fn a_reference_in_a_table_cell_or_emphasis_reads_as_its_label() {
    let content = super::super::markdown::Content::parse_labelled(
        "| Area | Status |\n| --- | --- |\n| Brokers | #20, with 6 brokers in beta. |",
        Arc::new(fixture()),
    );
    let [super::super::markdown::Item::Table { rows, .. }] = content.items() else {
        panic!("one table");
    };
    let [super::super::markdown::Item::Paragraph(cell)] = rows[0].cells[1].as_slice() else {
        panic!("a paragraph cell");
    };
    assert_eq!(
        &*cell.plain(),
        "\u{2007}\u{2007}#20, with 6 brokers in beta."
    );
    let text = paragraph("Merged in **#21**.");
    assert_eq!(&*text.plain(), "Merged in \u{2007}\u{2007}#21.");
}

#[test]
fn a_reference_in_code_a_link_or_an_unknown_repository_stays_as_written() {
    for source in [
        "Run `git log --grep #20`.",
        "[see #20](https://example.com/notes)",
        "[#20](https://example.com/notes)",
        "Not #20abc or abc#20.",
        "See https://example.com/docs#20 there.",
    ] {
        let text = paragraph(source);
        assert!(!text.plain().contains(GLYPH_SPACE), "{source}");
        assert!(!text.plain().contains("Retry"), "{source}");
    }
    // Before the chat's repository is known, a bare number names nothing.
    let content = super::super::markdown::Content::parse_labelled("Fixed by #20.", Arc::default());
    let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
        panic!("one paragraph");
    };
    assert_eq!(&*text.plain(), "Fixed by #20.");
    assert!(text.inlines().is_none());
    // A code block is the author's literal text.
    let content = super::super::markdown::Content::parse_labelled(
        "```\nFixed by #20\n```",
        Arc::new(fixture()),
    );
    let [super::super::markdown::Item::CodeBlock { .. }] = content.items() else {
        panic!("one code block: {:?}", content.items().len());
    };
}

#[test]
fn a_message_names_every_number_it_might_mean() {
    let reference = |repository: Option<(&str, &str)>, number| {
        Named::Reference(Reference {
            repository: repository.map(|(owner, name)| (owner.into(), name.into())),
            number,
        })
    };
    // A bare number names too what it may mean in a repository the
    // message names it in.
    let tools = Some(("acme", "tools"));
    assert_eq!(
        named("Fixed #20 and acme/tools#4 in `#7`; see #20 again, ##8 and #20abc."),
        [
            reference(None, 20),
            reference(tools, 4),
            reference(None, 4),
            reference(None, 7),
            reference(None, 8),
        ]
    );
    assert!(named("## Heading\n\nNo numbers, #only words.").is_empty());
    // An escape the source holds and the text shown does not.
    assert!(
        named("Fixed in acme/my\\_repo#4.").contains(&Named::Reference(Reference {
            repository: Some(("acme".into(), "my_repo".into())),
            number: 4
        }))
    );
}

#[test]
fn a_reference_relabels_when_its_pull_requests_address_changes() {
    let reference = Named::Reference(Reference {
        repository: None,
        number: 20,
    });
    let list = fixture_list();
    let mut moved = fixture_list();
    moved.pull_requests[0].pull_request.as_mut().unwrap().url =
        "https://github.com/ACME/Widgets/pull/20".into();
    assert!(!fixture::of(&list).reads_alike(&fixture::of(&moved), &reference));
    assert!(fixture::of(&list).reads_alike(&fixture::of(&list), &reference));
}

#[test]
fn a_reference_relabels_when_its_pull_request_or_repository_becomes_known() {
    let reference = |number| {
        Named::Reference(Reference {
            repository: None,
            number,
        })
    };
    let qualified = |number| {
        Named::Reference(Reference {
            repository: Some(("acme".into(), "tools".into())),
            number,
        })
    };
    let mut list = fixture_list();
    let without = fixture::of(&list);
    list.pull_requests.push(row(
        "acme",
        "widgets",
        99,
        Some(("Count brokers", PullRequestState::Open, false)),
    ));
    let with = fixture::of(&list);
    assert!(!without.reads_alike(&with, &reference(99)), "now known");
    assert!(without.reads_alike(&with, &reference(20)), "unchanged");
    assert!(
        without.reads_alike(&with, &reference(77)),
        "known to neither"
    );
    assert!(without.reads_alike(&with, &qualified(4)), "unchanged");
    // Without a repository a bare number means nothing, so learning the
    // chat's repository relabels a known one and no other.
    let unplaced = Labels::default();
    assert!(!unplaced.reads_alike(&with, &reference(20)));
    assert!(unplaced.reads_alike(&with, &reference(77)));
    assert!(!unplaced.reads_alike(&with, &qualified(4)));
    assert!(unplaced.reads_alike(&with, &qualified(5)));
}

#[test]
fn find_keeps_references_as_written_and_matches_expanded_addresses() {
    let labels = fixture();
    for source in [
        REFERENCES,
        "Merged in **acme/widgets#21**.",
        "Run `git log --grep #20`.",
        "Not #20abc or abc#20.",
        "Unknown #30.",
        "## Heading",
        "See [PR #20](https://example.com/notes).",
        "See \\#20 and acme/widgets#21.",
    ] {
        assert_eq!(rendition(source, &labels), None, "{source}");
    }
    assert_eq!(rendition("Fixed by #20.", &Labels::default()), None);
    assert_eq!(
        rendition(OPEN, &labels).as_deref(),
        Some("#20\u{a0}Retry stalled daemon handshakes")
    );
    // An `owner/repo` holding an `h`, which an address would start with.
    let mut list = fixture_list();
    list.pull_requests.push(row(
        "hashi",
        "hub",
        3,
        Some(("Hub sync", PullRequestState::Open, false)),
    ));
    assert_eq!(rendition("See hashi/hub#3.", &fixture::of(&list)), None);
}
