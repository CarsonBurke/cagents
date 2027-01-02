use super::*;
use cagents::agent::ActivityState;
use cagents::agent_execution::{
    Lineage, Placement, State,
    directory::{Delegation, Owner, Surface},
};

/// What a row adds beyond its ID, provider, state and account, most
/// pressing first, with its title cut to [`TITLE_WIDTH`].
fn context(
    row: &Row<'_>,
    length: usize,
    projects: bool,
    channel: Option<cagents::model::ChannelId>,
    now: u64,
) -> String {
    joined(
        &context_parts(row, length, projects, channel, now),
        TITLE_WIDTH,
    )
}

/// Bounds that cut nothing, for tests of what a row says.
const WIDE: Bounds = Bounds {
    rows: usize::MAX,
    width: usize::MAX,
};

/// Only the shell's full ID can push a cold row of [`large_directory`]
/// past the margin. Check that it gave up everything else first.
fn fits(line: &str, width: usize) -> bool {
    if line.width() <= width {
        return true;
    }
    let Some((columns, context)) = line.split_once('"') else {
        return false;
    };
    let Some((title, activity)) = context.split_once("\"; active ") else {
        return false;
    };
    let Some((age, rest)) = activity.split_once("; cache cold (553k tokens)") else {
        return false;
    };
    // ID, provider, state, label (or ten columns and a key), and gaps.
    columns.width() <= 36 + 8 + 7 + 21 + 4 * 2
        && title.width() <= MIN_TITLE_WIDTH
        && age.width() <= "18 hr ago".len()
        && matches!(rest, "" | "; resets in 5 hr")
}

/// [`list_human`]'s text for `rows`, uncut.
fn list_wide<'a>(rows: impl IntoIterator<Item = Row<'a>>, now: u64) -> String {
    list_human(rows, None, None, None, WIDE, now).text
}

/// [`sessions_human`], uncut, as `program ls` prints it.
fn sessions_wide(
    directory: &Sessions,
    placement: &BTreeMap<TerminalId, PanePlacement>,
    program: &str,
    now: u64,
) -> String {
    let listing = Listing {
        program,
        again: &format!("{program} ls"),
        widened: false,
        answerers_left_out: 0,
        elsewhere: &Elsewhere::default(),
        omitted_devices: &[],
    };
    sessions_human(directory, placement, &listing, WIDE, now)
}

pub(in crate::control) fn entry() -> Entry {
    let id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    Entry {
        id,
        surface: Surface::Chat,
        provider: Some(cagents::agent::Provider::Claude),
        title: Some("review\n\u{1b}title".into()),
        channel: None,
        view_scope: Some(Placement::Worktree {
            repository: "/fixture/.git".into(),
            path: "/fixture/linked".into(),
        }),
        channel_repository: None,
        lineage_channel: None,
        state: ActivityState::Waiting,
        directory: Some("/fixture/linked".into()),
        worktree: Some("/fixture/linked".into()),
        project: Some("/fixture/.git".into()),
        project_name: Some("Fixture".into()),
        delegation: Some(Delegation {
            agent: "00000000-0000-4000-8000-000000000002".parse().unwrap(),
            owner: Owner::User,
            run: Some("00000000-0000-4000-8000-000000000004".parse().unwrap()),
            run_state: Some(State::Interrupted),
        }),
        relation: Relation::Child,
        lineage: Lineage("00000000-0000-4000-8000-000000000003".parse().unwrap()),
    }
}

/// What a busy machine's daemon reports outside every open project: 150
/// sessions across six projects, most of them idle chats whose prompt
/// caches went cold, each titled by a long first prompt; a few working,
/// waiting, limited, failed or exited; on eight accounts whose readings
/// are mostly stale, one of them limited. The caller is a plain shell.
/// `now` is an hour past the newest activity.
pub(in crate::control) fn large_directory(now: u64) -> Sessions {
    use cagents::agent_execution::directory::{PromptCache, TtlBasis};
    const HOUR: u64 = 3600 * 1000;
    let projects = [
        "repositories",
        "trading_bot_0",
        "bitlearn",
        "redact",
        "dotfiles",
        "notes",
    ];
    let accounts: Vec<SessionAccount> = (0..8)
        .map(|index| {
            let mut account = SessionAccount {
                id: format!("claude/a84362d7-c93d-4130-af49-34e6fd23b5{index:02}")
                    .parse()
                    .unwrap(),
                label: Some(format!("person{index}@example.com")),
                status: Some(if index == 0 {
                    cagents::account::UsageStatus::Limited
                } else {
                    cagents::account::UsageStatus::Warning
                }),
                ..account(if index == 0 { 0.0 } else { 0.5 }, index != 0)
            };
            account.remaining[0].window.resets_at = Some((now / 1000 + 3 * 86_400) as i64);
            account
        })
        .collect();
    let caller = live(Entry {
        directory: Some("/home/person".into()),
        ..shell("ffffffff-0000-4000-8000-000000000000", Relation::Myself)
    });
    let sessions = (0..150u64)
        .map(|index| {
            let project = projects[index as usize % projects.len()];
            let mut session = entry();
            session.id = format!("{index:08x}-0000-4000-8000-000000000001")
                .parse()
                .unwrap();
            session.lineage = Lineage(session.id);
            session.relation = Relation::Peer;
            session.delegation = None;
            session.view_scope = None;
            session.provider = Some(if index % 3 == 0 {
                cagents::agent::Provider::Antigravity
            } else {
                cagents::agent::Provider::Claude
            });
            session.project = Some(format!("/home/person/{project}/.git").into());
            session.project_name = Some(project.into());
            session.directory =
                Some(format!("/home/person/{project}/.worktrees/task-{index}").into());
            session.worktree = session.directory.clone();
            session.title = Some(format!(
                "first prompt {index}: please look into why the nightly job keeps                      failing on the integration lane and fix whatever is wrong with it"
            ));
            session.state = match index {
                0..4 => ActivityState::Working,
                4..6 => ActivityState::Question,
                _ => ActivityState::Idle,
            };
            let mut member = live(session);
            member.active_at = Some(now - HOUR - index * 7 * 60 * 1000);
            member.account = Some(accounts[index as usize % accounts.len()].clone());
            member.cache = Some(PromptCache {
                requested_at: now - 2 * HOUR - index * 60 * 1000,
                ttl_ms: HOUR,
                basis: TtlBasis::Assumed,
                context_tokens: 553_000,
            });
            match index {
                6 => {
                    member.limit = Some(UsageLimit {
                        summary: "Claude weekly limit reached".into(),
                        reset: None,
                        resets_at: Some((now / 1000 + 5 * 3600) as i64),
                    });
                    member.account = Some(accounts[0].clone());
                }
                7 => member.failure = Some("provider exited with status 1".into()),
                8 | 9 => member.exited = true,
                // Long gone, however it ended, it needs no attention.
                149 => {
                    member.exited = true;
                    member.failure = Some("provider exited with status 1".into());
                }
                _ => {}
            }
            member
        })
        .collect();
    Sessions {
        caller: Some(caller),
        scope: Scope::All,
        sessions,
    }
}

/// The size of `text`: its lines and bytes.
pub(in crate::control) fn size(text: &str) -> (usize, usize) {
    (text.lines().count(), text.len())
}

/// The default listing of a busy machine fits a page: the sessions
/// that need attention, then the most recently active, each on one line,
/// and a line saying what it left out and how to list it.
#[test]
fn a_large_state_lists_in_a_bounded_page() {
    let now = 1_800_000_000_000;
    let directory = large_directory(now);
    let bounds = Bounds {
        rows: super::super::budget::DEFAULT_ROWS,
        width: super::super::budget::LINE_WIDTH,
    };
    let listing = Listing {
        program: "cagents",
        again: "cagents ls",
        widened: true,
        answerers_left_out: 0,
        elsewhere: &Elsewhere::default(),
        omitted_devices: &[],
    };
    let human = sessions_human(&directory, &BTreeMap::new(), &listing, bounds, now);
    let (lines, bytes) = size(&human);
    assert!(
        lines <= 30 && bytes <= 3_200,
        "{lines} lines, {bytes} bytes:\n{human}"
    );
    // Every line keeps to the width, the hint's too.
    for line in human.lines() {
        assert!(fits(line, bounds.width), "{line}");
    }
    let rows: Vec<&str> = human.lines().skip(1).take(bounds.rows).collect();
    assert!(rows[0].ends_with("; me"), "{human}");
    // Working, waiting, limited and failed sessions come first.
    for (row, state) in rows[1..].iter().zip([
        "waiting", "waiting", "limited", "idle", "working", "working", "working", "working",
    ]) {
        assert!(row.contains(&format!(" {state} ")), "{row}\n{human}");
    }
    // Each says first what it is about, then when it was active.
    assert!(
        rows[1..]
            .iter()
            .all(|row| row.contains("  \"first prompt") && row.contains("\"; active ")),
        "{human}"
    );
    // A limited row cut short still says when it can work again.
    assert!(
        rows.iter()
            .any(|row| row.contains(" limited ") && row.contains("; resets in 5 hr")),
        "{human}"
    );
    assert!(!human.contains("00000095"), "{human}");
    assert!(
        human.contains(
            "\n+131 more chats and terminals (idle 130, exited 1; bitlearn 22, dotfiles 22, notes 22, \
                 redact 22 and 2 more projects)\n\
                 (not run in an open project, so listing all of them)\n\n\
                 PROVIDER  ACCOUNT       LEFT          RESETS\n\
                 claude    person0@exa…  0% of Weekly  in 3 days\n"
        ),
        "{human}"
    );
    assert!(!human.contains("(stale)"), "{human}");
    assert!(
        human.ends_with(
            "\nhint: `cagents ls --limit 0` lists them all; \
                 `cagents ls --project NAME` lists one project's;\n      \
                 `cagents transcript SESSION` reads one; \
                 `cagents send SESSION MESSAGE` messages one;\n      \
                 `cagents work show 123` says who holds pull request 123;\n      \
                 `cagents account list` shows what is left of every account"
        ),
        "{human}"
    );

    // Asked for all of them, every row is listed, each still on one line.
    let all = sessions_human(
        &directory,
        &BTreeMap::new(),
        &listing,
        Bounds {
            rows: usize::MAX,
            ..bounds
        },
        now,
    );
    let listed = all
        .lines()
        .skip(1)
        .take_while(|line| !line.starts_with('('))
        .count();
    assert_eq!(listed, 151, "{all}");
    assert!(!all.contains(" more chat"), "{all}");
    assert!(all.lines().all(|line| fits(line, bounds.width)), "{all}");
}

/// #7395: IDs that only their last digit tells apart and long account labels
/// leave a row's context too little room, so the labels are cut and the row
/// still fits.
#[test]
fn long_account_labels_give_way_beside_long_ids() {
    let now = 1_800_000_000_000;
    let mut directory = large_directory(now);
    directory.sessions.last_mut().unwrap().session.id =
        "ffffffff-0000-4000-8000-000000000001".parse().unwrap();
    for member in directory.caller.iter_mut().chain(&mut directory.sessions) {
        if let Some(account) = &mut member.account {
            account.label = Some(format!(
                "{}-on-a-long-label",
                account.label.as_deref().unwrap_or("someone")
            ));
        }
    }
    let bounds = Bounds {
        rows: usize::MAX,
        width: super::super::budget::LINE_WIDTH,
    };
    let listing = Listing {
        program: "cagents",
        again: "cagents ls",
        widened: true,
        answerers_left_out: 0,
        elsewhere: &Elsewhere::default(),
        omitted_devices: &[],
    };
    let human = sessions_human(&directory, &BTreeMap::new(), &listing, bounds, now);
    assert!(
        human.contains("ffffffff-0000-4000-8000-000000000000"),
        "{human}"
    );
    for line in human.lines() {
        assert!(fits(line, bounds.width), "{line}\n{human}");
    }
    // The rows and the account table name the account alike.
    assert!(human.contains("  person0@exa…  \""), "{human}");
    assert!(
        human.contains("\nclaude    person0@exa…  0% of Weekly"),
        "{human}"
    );
    // Accounts whose cut labels would read alike keep their keys, which
    // differ early, as random ones do.
    for member in directory.caller.iter_mut().chain(&mut directory.sessions) {
        if let Some(account) = &mut member.account {
            let id = account.id.as_str().to_owned();
            account.id = format!(
                "claude/{}0fba49-c93d-4130-af49-34e6fd23b500",
                &id[id.len() - 2..]
            )
            .parse()
            .unwrap();
            account.label = Some("someone-with-a-long-label@example.com".into());
        }
    }
    let alike = sessions_human(&directory, &BTreeMap::new(), &listing, bounds, now);
    // Past the caller, the first sixteen rows use all eight accounts.
    let rows: Vec<&str> = alike.lines().skip(2).take(16).collect();
    let accounts: std::collections::BTreeSet<&str> = rows
        .iter()
        .map(|row| {
            row.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .nth(3)
                .unwrap()
        })
        .collect();
    assert_eq!(accounts.len(), 8, "{alike}");
    for line in alike.lines() {
        assert!(fits(line, bounds.width), "{line}\n{alike}");
    }
}

/// `whoami` outside cagents and a channel's members are cut to the same
/// page.
#[test]
fn whoami_and_a_channel_list_in_a_bounded_page() {
    let now = 1_800_000_000_000;
    let mut directory = large_directory(now);
    let bounds = Bounds {
        rows: super::super::budget::DEFAULT_ROWS,
        width: super::super::budget::LINE_WIDTH,
    };
    directory.caller = None;
    let peers = related(&directory);
    let who = whoami_human(&directory, &peers, "cagents", bounds, now);
    let (lines, bytes) = size(&who);
    assert!(
        lines <= 30 && bytes <= 3_200,
        "{lines} lines, {bytes} bytes:\n{who}"
    );
    assert!(
        who.contains("\n+130 more chats and terminals (idle 129, exited 1; "),
        "{who}"
    );
    assert!(
        who.contains("hint: `cagents ls --limit 0` lists all of them here; "),
        "{who}"
    );

    let channel = "00000000-0000-4000-8000-0000000000c1".parse().unwrap();
    let members = Members {
        channel,
        caller: None,
        sessions: directory.sessions,
    };
    let human = members_human(&members, 0, "cagents", "cagents ls --channel", bounds, now);
    let (lines, bytes) = size(&human);
    assert!(
        lines <= 30 && bytes <= 3_200,
        "{lines} lines, {bytes} bytes:\n{human}"
    );
    assert!(
        human.contains("hint: `cagents ls --channel --limit 0` lists them all; "),
        "{human}"
    );
}

/// A row with more to say than its line has room for keeps its title
/// readable: where it runs gives way, then the reason is cut, then its
/// project goes. When it was active and that its cache is cold always show.
#[test]
fn a_crowded_row_gives_way_by_what_matters_least() {
    let parts = || {
        vec![
            Part::Title("a title that goes on and on and on".into()),
            Part::Essential("active 1 hr ago".into()),
            Part::Essential("cache cold (553k tokens)".into()),
            Part::Reason("failed: provider exited: Claude weekly limit reached".into()),
            Part::Optional(Rank::Project, "[notes]".into()),
            Part::Optional(Rank::Directory, "/a/long/directory".into()),
        ]
    };
    let full = joined(&parts(), TITLE_WIDTH);
    assert_eq!(fitted(parts(), 200), full);
    assert_eq!(
        fitted(parts(), full.len() - 1),
        "\"a title that goes on and on and…\"; active 1 hr ago; cache cold (553k tokens); \
             failed: provider exited: Claude weekly limit reached; [notes]; /a/long/directory"
    );
    assert_eq!(
        fitted(parts(), full.len() - 19),
        "\"a title that goes on and on and on\"; active 1 hr ago; cache cold (553k tokens); \
             failed: provider exited: Claude weekly limit reached; [notes]"
    );
    let crowded = fitted(parts(), 120);
    assert!(
        crowded.starts_with(
            "\"a title that goes on and on and…\"; active 1 hr ago; cache cold (553k tokens); \
                 failed: provider exited: Claude"
        ) && crowded.ends_with("…; [notes]"),
        "{crowded}"
    );
    assert_eq!(
        fitted(parts(), 107),
        "\"a title that goes on and on and…\"; active 1 hr ago; cache cold (553k tokens); \
             failed: provider exited: Cl…"
    );
    for room in [10, MIN_CONTEXT_WIDTH] {
        assert_eq!(
            fitted(parts(), room),
            "\"a title that go…\"; active 1 hr ago; cache cold (553k tokens)"
        );
    }
}

/// A reason yields before a readable title is crushed, and a grapheme wider
/// than its characters still fits within the row. With several reasons the
/// short one leaves room for the rest.
#[test]
fn a_row_cuts_each_reason_to_its_share() {
    let parts = vec![
        Part::Title("x".repeat(20)),
        Part::Reason(format!("{}#\u{fe0f}…", "a".repeat(15))),
    ];
    let row = fitted(parts, MIN_CONTEXT_WIDTH);
    assert_eq!(row, format!("\"{}\"; {}…", "x".repeat(20), "a".repeat(15)));
    assert_eq!(row.width(), MIN_CONTEXT_WIDTH);

    let parts = vec![
        Part::Reason("a".repeat(60)),
        Part::Reason("short".into()),
        Part::Reason("b".repeat(90)),
    ];
    assert_eq!(
        fitted(parts, 70),
        format!("{}…; short; {}…", "a".repeat(30), "b".repeat(29))
    );
}

/// A row names its account only where that is short of its allowance or
/// differs from the one most rows of its provider use, which is said once.
#[test]
fn rows_name_the_accounts_that_matter() {
    let healthy = |id: &str, label: &str| SessionAccount {
        id: id.parse().unwrap(),
        label: Some(label.into()),
        status: Some(cagents::account::UsageStatus::Ok),
        ..account(0.9, false)
    };
    let row = |index: usize, account: Option<SessionAccount>| {
        let mut session = entry();
        session.id = format!("{index}0000000-0000-4000-8000-000000000001")
            .parse()
            .unwrap();
        session.delegation = None;
        let mut member = live(session);
        member.account = account;
        member
    };
    let usual = healthy("claude/a84362d7-c93d-4130-af49-34e6fd23b531", "usual");
    let other = healthy("claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11", "other");
    let listed = |rows: &[Member]| list_wide(rows.iter().map(Row::from), 0);

    let mut rows = vec![row(1, Some(usual.clone())), row(2, Some(usual.clone()))];
    let same = listed(&rows);
    assert!(!same.contains("ACCOUNT"), "{same}");
    assert!(
        same.ends_with("\n(project Fixture at /fixture; claude on usual)"),
        "{same}"
    );

    rows.push(row(3, Some(other.clone())));
    let differs = listed(&rows);
    let lines: Vec<&str> = differs.lines().collect();
    assert!(
        !lines[1].contains("usual") && !lines[2].contains("usual"),
        "{differs}"
    );
    assert!(lines[3].contains("  other  "), "{differs}");
    assert!(
        lines[4].ends_with("; claude on usual unless a row names another)"),
        "{differs}"
    );

    // One that is out is named on each of its rows, and in the table.
    rows[0].limit = Some(UsageLimit {
        summary: "Claude usage limit reached".into(),
        reset: None,
        resets_at: None,
    });
    let out = listed(&rows);
    assert_eq!(out.matches("  usual  ").count(), 3, "{out}");
    assert!(!out.contains("claude on"), "{out}");

    // Nothing is said of the usual one where a row's own is unknown, nor
    // where no account is used by most.
    for last in [row(3, None), row(3, Some(other))] {
        let rows = if last.account.is_none() {
            vec![
                row(1, Some(usual.clone())),
                row(2, Some(usual.clone())),
                last,
            ]
        } else {
            vec![row(1, Some(usual.clone())), last]
        };
        let named = listed(&rows);
        assert!(named.contains("  usual  "), "{named}");
        assert!(!named.contains("claude on"), "{named}");
    }
}

/// A session that has exited waits on nothing, however it ended; a peer
/// in the caller's checkout comes before others idle elsewhere.
#[test]
fn only_live_sessions_are_held_up_and_neighbours_come_first() {
    let mut peer = live(Entry {
        relation: Relation::Peer,
        delegation: None,
        state: ActivityState::Idle,
        ..entry()
    });
    assert_eq!(urgency(&peer, &|_| false), 8);
    assert_eq!(urgency(&peer, &|_| true), 7);
    peer.failure = Some("provider exited with status 1".into());
    assert_eq!(urgency(&peer, &|_| false), 5);
    peer.exited = true;
    assert_eq!(urgency(&peer, &|_| false), 8);
}

#[test]
fn held_and_working_children_rank_ahead_of_idle_children_under_default_limit() {
    const MINUTE: u64 = 60_000;
    let now = 1_800_000_000_000;
    let mut me = live(entry());
    me.session.id = "00000000-0000-4000-8000-000000000000".parse().unwrap();
    me.session.lineage = Lineage(me.session.id);
    me.session.relation = Relation::Myself;
    me.session.delegation = None;
    me.session.state = ActivityState::Working;

    let child = |index: u64, state: ActivityState, run_state: State, active_at: Option<u64>| {
        let mut session = entry();
        session.id = format!("{index:08x}-0000-4000-8000-000000000001")
            .parse()
            .unwrap();
        session.lineage = Lineage(session.id);
        session.relation = Relation::Child;
        session.state = state;
        session.title = Some(format!("child-{index}"));
        let delegation = session.delegation.as_mut().unwrap();
        delegation.owner = Owner::Session(me.session.lineage);
        delegation.run_state = Some(run_state);
        let mut member = live(session);
        member.active_at = active_at;
        member
    };

    // 22 idle children with newer timestamps than the held children below.
    let mut children: Vec<Member> = (1..=22)
        .map(|index| {
            child(
                index,
                ActivityState::Idle,
                State::Succeeded,
                Some(now - index * MINUTE),
            )
        })
        .collect();
    let working = child(
        23,
        ActivityState::Working,
        State::Running,
        Some(now - 30 * MINUTE),
    );
    let waiting = child(
        24,
        ActivityState::Approval,
        State::Waiting,
        Some(now - 40 * MINUTE),
    );
    let failed = child(
        25,
        ActivityState::Idle,
        State::Failed,
        Some(now - 50 * MINUTE),
    );
    let interrupted = child(
        26,
        ActivityState::Idle,
        State::Interrupted,
        Some(now - 60 * MINUTE),
    );
    children.extend([working, waiting, failed, interrupted]);

    let (shown, omitted) = ranked(
        std::iter::once(&me).chain(children.iter()),
        |_| false,
        super::super::budget::DEFAULT_ROWS,
    );
    assert_eq!(shown.len(), super::super::budget::DEFAULT_ROWS);
    assert_eq!(omitted.len(), 7);
    assert_eq!(shown[0].session.relation, Relation::Myself);

    // Waiting, failed, and interrupted children come first (ordered by recency),
    // then the working child, then the most recently active idle children.
    let shown_titles: Vec<&str> = shown[1..]
        .iter()
        .map(|member| member.session.title.as_deref().unwrap())
        .collect();
    assert_eq!(
        shown_titles[..4],
        ["child-24", "child-25", "child-26", "child-23"]
    );
    assert_eq!(shown_titles[4], "child-1");
    assert_eq!(shown_titles[18], "child-15");

    // Only the oldest idle children were truncated by the default limit of 20.
    let omitted_titles: Vec<&str> = omitted
        .iter()
        .map(|member| member.session.title.as_deref().unwrap())
        .collect();
    assert_eq!(
        omitted_titles,
        [
            "child-16", "child-17", "child-18", "child-19", "child-20", "child-21", "child-22"
        ]
    );
}

#[test]
fn ranked_orders_ties_by_most_recent_active_at() {
    const MINUTE: u64 = 60_000;
    let now = 1_800_000_000_000;
    let peer = |index: u64, active_at: Option<u64>| {
        let mut session = entry();
        session.id = format!("{index:08x}-0000-4000-8000-000000000001")
            .parse()
            .unwrap();
        session.lineage = Lineage(session.id);
        session.relation = Relation::Peer;
        session.delegation = None;
        session.state = ActivityState::Idle;
        session.title = Some(format!("peer-{index}"));
        let mut member = live(session);
        member.active_at = active_at;
        member
    };

    let oldest = peer(1, Some(now - 30 * MINUTE));
    let newest = peer(2, Some(now - 5 * MINUTE));
    let unknown = peer(3, None);
    let middle = peer(4, Some(now - 15 * MINUTE));

    let (shown, omitted) = ranked([&oldest, &unknown, &middle, &newest], |_| false, 10);
    assert!(omitted.is_empty());
    let titles: Vec<&str> = shown
        .iter()
        .map(|member| member.session.title.as_deref().unwrap())
        .collect();
    assert_eq!(titles, ["peer-2", "peer-4", "peer-1", "peer-3"]);
    assert_eq!(
        session_row(&newest, None, Detail::Sparse, now)["active_at"],
        json!((now - 5 * MINUTE) / 1000)
    );
    assert!(
        context(&Row::from(&newest), 8, false, None, now).contains("active 5 min ago"),
        "{}",
        context(&Row::from(&newest), 8, false, None, now)
    );
}

#[test]
fn tree_format_member_line_shows_limit_failure_and_active_at() {
    const MINUTE: u64 = 60_000;
    let now = 3_600_000;

    let mut limited = live(entry());
    limited.session.title = Some("Rate-limited worker".into());
    limited.failure = Some("Claude weekly limit reached · resets 3pm".into());
    limited.limit = Some(UsageLimit {
        summary: "Claude weekly limit reached".into(),
        reset: Some("3pm".into()),
        resets_at: Some((now / 1000 + 2 * 3600) as i64),
    });
    limited.active_at = Some(now - 15 * MINUTE);
    let limited_line = format_member_line_at(&limited, now);
    assert!(
        limited_line.contains("stopped, resets in 2 hr: Claude weekly limit reached"),
        "{limited_line}"
    );
    assert!(limited_line.contains("active 15 min ago"), "{limited_line}");
    assert!(
        !limited_line.contains("failed:"),
        "the limit already says what failed: {limited_line}"
    );

    let mut failed = live(entry());
    failed.session.title = Some("Failed worker".into());
    failed.failure = Some("provider\nexited\u{1b}status 1".into());
    failed.active_at = Some(now - 10 * MINUTE);
    let failed_line = format_member_line_at(&failed, now);
    assert!(
        failed_line.contains("failed: provider exited status 1"),
        "{failed_line}"
    );
    assert!(failed_line.contains("active 10 min ago"), "{failed_line}");
    assert!(!failed_line.contains('\u{1b}'), "{failed_line:?}");
}

/// #2073: a conversation no pane shows says so in both listings.
#[test]
fn a_session_no_pane_shows_says_so_and_how_to_show_it() {
    let mut entry = entry();
    entry.delegation = None;
    entry.view_scope = None;
    entry.relation = Relation::Peer;
    let id = entry.id;
    let directory = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![live(entry)],
    };
    let unshown = BTreeMap::from([(id, PanePlacement::Unshown)]);
    let listed = sessions_wide(&directory, &unshown, "cagents", 0);
    assert!(listed.contains("no pane"), "{listed}");
    assert!(
        listed.contains(
            "`cagents channel move SESSION --to CHANNEL` shows one with no pane in a channel"
        ),
        "{listed}"
    );
    assert!(!sessions_wide(&directory, &BTreeMap::new(), "cagents", 0).contains("no pane"));

    let mut data = listing_json(json!({}), &directory.sessions, None, &[], 0);
    annotate_placement(&mut data, &unshown);
    assert_eq!(data["sessions"][0]["no_pane"], json!(true));
    let mut data = listing_json(json!({}), &directory.sessions, None, &[], 0);
    annotate_placement(&mut data, &BTreeMap::new());
    assert!(data["sessions"][0].get("no_pane").is_none());

    let ambiguous = BTreeMap::from([(id, PanePlacement::Ambiguous)]);
    let listed = sessions_wide(&directory, &ambiguous, "cagents", 0);
    assert!(listed.contains("multiple panes"), "{listed}");
    assert!(!listed.contains("no pane"), "{listed}");
    assert!(
        listed.contains("channel move PANE --to CHANNEL"),
        "{listed}"
    );
    annotate_placement(&mut data, &ambiguous);
    assert_eq!(data["sessions"][0]["pane_ambiguous"], json!(true));
    assert!(data["sessions"][0].get("no_pane").is_none());
}

#[test]
fn a_session_with_a_cold_cache_says_so_only_where_it_matters() {
    use cagents::agent_execution::directory::{PromptCache, TtlBasis};
    const HOUR: u64 = 3600 * 1000;
    let mut member = live(entry());
    member.cache = Some(PromptCache {
        requested_at: 0,
        ttl_ms: HOUR,
        basis: TtlBasis::Assumed,
        context_tokens: 120_000,
    });
    let row = |member: &Member, now| context(&Row::from(member), 8, false, None, now);
    assert!(row(&member, 2 * HOUR).contains("\"; cache cold (120k tokens); "));
    assert_eq!(
        session_row(&member, None, Detail::Sparse, 2 * HOUR)["cache"],
        json!({
            "cold": true,
            "expires_at": 3600,
            "context_tokens": 120_000,
            "basis": "assumed",
        })
    );
    assert_eq!(session_json(&member, 2 * HOUR)["cache"]["cold"], true);

    // Still warm, too little context to matter, the caller itself, or
    // working: nothing to say.
    let quiet = |member: &Member, now| {
        assert!(!row(member, now).contains("cache"), "{}", row(member, now));
        assert!(
            session_row(member, None, Detail::Sparse, now)
                .get("cache")
                .is_none()
        );
        assert!(session_json(member, now).get("cache").is_none());
    };
    quiet(&member, HOUR / 2);
    let mut small = member.clone();
    small.cache.as_mut().unwrap().context_tokens = 4_000;
    quiet(&small, 2 * HOUR);
    let mut me = member.clone();
    me.session.relation = Relation::Myself;
    quiet(&me, 2 * HOUR);
    let mut working = member.clone();
    working.session.state = ActivityState::Working;
    quiet(&working, 2 * HOUR);
    // Where nothing says how long the provider keeps a cache, an hour without
    // activity counts, and only JSON tells that it is a guess.
    let mut untold = member.clone();
    untold.cache = None;
    untold.active_at = Some(HOUR);
    quiet(&untold, 3 * HOUR);
    untold.context = Some(cagents::agent_execution::directory::ContextUsage {
        tokens: 131_000,
        budget: None,
    });
    quiet(&untold, 2 * HOUR - 1);
    assert!(row(&untold, 2 * HOUR).contains("; active 1 hr ago; cache cold (131k tokens); "));
    assert_eq!(
        session_row(&untold, None, Detail::Sparse, 2 * HOUR)["cache"],
        json!({
            "cold": true,
            "expires_at": 7200,
            "context_tokens": 131_000,
            "basis": "guessed",
        })
    );
    // A turn that worked long before it asked for something made its latest
    // request then, not when it started.
    let mut asking = untold.clone();
    asking.session.state = ActivityState::Approval;
    asking.request = Some(
        serde_json::from_value(json!({"kind": "Approval", "summary": "Run cargo test?"})).unwrap(),
    );
    asking.request.as_mut().unwrap().asked_at_ms = Some(3 * HOUR);
    quiet(&asking, 4 * HOUR - 1);
    assert!(row(&asking, 4 * HOUR).contains("; cache cold (131k tokens); "));
    // Nor does one asked before its latest activity count from the request.
    asking.active_at = Some(4 * HOUR);
    quiet(&asking, 5 * HOUR - 1);
    // Nothing tells when one that waits on its subagents handed over to them.
    let mut handed_over = untold.clone();
    handed_over.session.state = ActivityState::Background;
    quiet(&handed_over, 9 * HOUR);
    // What its provider did tell still counts.
    handed_over.cache = member.cache;
    assert!(row(&handed_over, 9 * HOUR).contains("cache cold (120k tokens)"));
    // Selected, it is reported whatever it says.
    assert_eq!(
        session_row(&member, None, Detail::Complete, HOUR / 2)["cache"]["cold"],
        false
    );
}

/// `--fields` takes every name a row reports, so a script can ask for just
/// what it read in `--json`.
#[test]
fn every_field_of_a_row_can_be_selected() {
    let row = session_row(&live(entry()), None, Detail::Complete, 0);
    for field in row.as_object().unwrap().keys() {
        assert!(FIELDS.contains(&field.as_str()), "{field}");
    }
}

/// A provider's own words for when a limit resets are never left out of a
/// row, so they are cut to what a date would take.
#[test]
fn a_providers_long_reset_wording_is_cut() {
    let mut member = live(entry());
    member.limit = Some(UsageLimit {
        summary: "Claude usage limit reached".into(),
        reset: Some("Nov 15, 8am (America/Vancouver)".into()),
        resets_at: None,
    });
    let shown = context(&Row::from(&member), 8, false, None, 0);
    let reset = shown
        .split("; ")
        .find(|part| part.starts_with("resets "))
        .unwrap_or_else(|| panic!("{shown}"));
    assert!(reset.starts_with("resets Nov 15, 8am"), "{shown}");
    assert!(reset.width() <= 28 && reset.ends_with('…'), "{shown}");
}

/// `cagents send` asks first only where the context is large and the cache is
/// known to be gone. A lifetime nothing measured counts only after a day.
#[test]
fn a_sender_is_asked_only_about_a_chat_known_to_be_cold() {
    use cagents::agent_execution::directory::{ContextUsage, PromptCache, TtlBasis};
    const HOUR: u64 = 3600 * 1000;
    let mut told = live(entry());
    told.active_at = Some(0);
    told.cache = Some(PromptCache {
        requested_at: 0,
        ttl_ms: HOUR,
        basis: TtlBasis::Reported,
        context_tokens: 160_000,
    });
    assert_eq!(told.asked_about(HOUR - 1), None);
    let cost = told.asked_about(14 * HOUR).unwrap();
    assert_eq!(
        (cost.inactive_ms, cost.context_tokens),
        (14 * HOUR, 160_000)
    );

    let mut small = told.clone();
    small.cache.as_mut().unwrap().context_tokens = 100_000;
    assert_eq!(small.asked_about(14 * HOUR), None);
    assert!(small.wake_cost(14 * HOUR).is_some());
    let mut limited = told.clone();
    limited.limit = Some(UsageLimit {
        summary: "Claude weekly limit reached".into(),
        reset: None,
        resets_at: None,
    });
    assert_eq!(limited.asked_about(14 * HOUR), None);

    let mut assumed = told.clone();
    assumed.cache.as_mut().unwrap().basis = TtlBasis::Assumed;
    let mut guessed = told.clone();
    guessed.cache = None;
    guessed.context = Some(ContextUsage {
        tokens: 160_000,
        budget: None,
    });
    // One that waits for an answer was active when it asked.
    let mut asking = guessed.clone();
    asking.session.state = ActivityState::Approval;
    asking.request = Some(
        serde_json::from_value(json!({"kind": "Approval", "summary": "Run cargo test?"})).unwrap(),
    );
    asking.request.as_mut().unwrap().asked_at_ms = Some(10 * HOUR);
    assert_eq!(asking.asked_about(34 * HOUR - 1), None);
    assert_eq!(
        asking.asked_about(34 * HOUR).unwrap().inactive_ms,
        24 * HOUR
    );
    for untold in [assumed, guessed] {
        assert!(untold.wake_cost(14 * HOUR).is_some());
        assert_eq!(untold.asked_about(24 * HOUR - 1), None);
        assert!(untold.asked_about(24 * HOUR).is_some());
    }
}

/// What an agent left running is said in every form of a listing, and
/// nowhere once it exits or is back at work.
#[test]
fn a_session_says_which_command_goes_on() {
    use cagents::agent::background::{Background, Task, Tasks};
    let mut member = live(entry());
    member.background = Some(Background {
        tasks: Tasks::new([Task::new(None, "cargo build", true)]),
        ..Default::default()
    });
    let mut says = "";
    for (state, label, sentence) in [
        (
            ActivityState::Background,
            "background",
            "Waiting for a background command: cargo build",
        ),
        (
            ActivityState::LeftRunning,
            "left_running",
            "A background command is still running: cargo build",
        ),
    ] {
        says = sentence;
        member.session.state = state;
        let row = session_row(&member, None, Detail::Sparse, 0);
        assert_eq!(row["state"], label);
        assert_eq!(row["background"], says);
        assert!(context(&Row::from(&member), 8, false, None, 0).contains(says));
        assert!(format_member_line(&member).contains(says));
    }
    assert_eq!(member.state_label(), Some("left running"));

    let mut working = member.clone();
    working.session.state = ActivityState::Working;
    working.background = None;
    member.exited = true;
    for member in [working, member] {
        let row = session_row(&member, None, Detail::Sparse, 0);
        assert!(row.get("background").is_none());
        assert!(!format_member_line(&member).contains(says));
    }
}

/// What a waiting session asks is said in every form of a listing, until it
/// exits.
#[test]
fn a_session_says_what_it_asks() {
    let mut member = live(entry());
    member.session.state = ActivityState::Approval;
    member.request = Some(
        serde_json::from_value(json!({"kind": "Approval", "summary": "Run cargo test?"})).unwrap(),
    );
    assert_eq!(
        session_row(&member, None, Detail::Sparse, 0)["needs"],
        "Run cargo test?"
    );
    assert!(
        session_row(&member, None, Detail::Sparse, 0)
            .get("asked_at_ms")
            .is_none()
    );
    assert!(context(&Row::from(&member), 8, false, None, 0).contains("needs: Run cargo test?"));
    assert!(format_member_line_at(&member, 0).contains("needs: Run cargo test?"));

    // When asked_at_ms is present, human views show the wait duration and JSON
    // carries asked_at_ms.
    let now = 20 * 60_000;
    let asked_at = 8 * 60_000;
    member.request.as_mut().unwrap().asked_at_ms = Some(asked_at);
    assert_eq!(
        session_row(&member, None, Detail::Sparse, now)["asked_at_ms"],
        asked_at
    );
    assert!(
        context(&Row::from(&member), 8, false, None, now)
            .contains("needs (waiting 12 min): Run cargo test?")
    );
    assert!(
        format_member_line_at(&member, now).contains("needs (waiting 12 min): Run cargo test?")
    );
    let tree = topology_human_at(
        &cagents::agent_execution::topology::build_topology(&Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![member.clone()],
        }),
        now,
    );
    assert!(tree.contains("waiting 12 min): Run cargo test?"), "{tree}");

    member.exited = true;
    assert!(
        session_row(&member, None, Detail::Sparse, now)
            .get("needs")
            .is_none()
    );
    assert!(
        session_row(&member, None, Detail::Sparse, now)
            .get("asked_at_ms")
            .is_none()
    );
}

/// The state a listing names is what the daemon knows, not only what the
/// provider last said; an older daemon can't say, and then it is that.
#[test]
fn a_listing_names_what_the_daemon_knows_an_agent_is_doing() {
    use cagents::agent::standing::{Failure, Standing};
    let mut member = live(entry());
    for (reported, standing, says) in [
        (ActivityState::Idle, None, "idle"),
        (ActivityState::Working, None, "working"),
        (ActivityState::Idle, Some(Standing::Idle), "idle"),
        (
            ActivityState::Unknown,
            Some(Standing::Failed(Failure::Crashed)),
            "crashed",
        ),
        (
            ActivityState::Idle,
            Some(Standing::Failed(Failure::CutOff)),
            "cut off",
        ),
        // What the failed turn left running or planned isn't the news.
        (
            ActivityState::LeftRunning,
            Some(Standing::Failed(Failure::Failed)),
            "failed",
        ),
        (
            ActivityState::Scheduled,
            Some(Standing::Failed(Failure::Failed)),
            "failed",
        ),
        // It is still in its turn, waiting for what runs.
        (
            ActivityState::Background,
            Some(Standing::Failed(Failure::Failed)),
            "background",
        ),
        (ActivityState::Idle, Some(Standing::Starting), "starting"),
        (ActivityState::Working, Some(Standing::Stopping), "stopping"),
        (ActivityState::Idle, Some(Standing::NotConnected), "unknown"),
        // It asked to save a command, which its provider knows nothing of.
        (ActivityState::Idle, Some(Standing::Approval), "waiting"),
        (ActivityState::Working, Some(Standing::Approval), "waiting"),
        // The two were read apart and can't both hold.
        (
            ActivityState::Working,
            Some(Standing::Failed(Failure::Failed)),
            "working",
        ),
        (ActivityState::Idle, Some(Standing::Stopping), "idle"),
    ] {
        member.session.state = reported;
        member.standing = standing;
        assert_eq!(
            member.state_label(),
            Some(says),
            "{reported:?} {standing:?}"
        );
        let word = says.replace(' ', "_");
        assert_eq!(session_row(&member, None, Detail::Sparse, 0)["state"], word);
        assert!(format_member_line(&member).contains(&word));
    }
}

/// One that exited is named by what stopped it, where the daemon knows, and
/// `--json` says apart that no program is left.
#[test]
fn an_exited_agent_is_named_by_what_stopped_it() {
    use cagents::agent::standing::{Failure, Standing};
    let mut member = live(entry());
    assert_eq!(
        session_row(&member, None, Detail::Sparse, 0).get("exited"),
        None
    );
    member.exited = true;
    for (standing, says, exited) in [
        (Some(Standing::Failed(Failure::Crashed)), "crashed", true),
        (Some(Standing::Failed(Failure::CutOff)), "cut_off", true),
        (Some(Standing::Failed(Failure::Failed)), "failed", true),
        (Some(Standing::Limited), "limited", true),
        // Its state says it already.
        (Some(Standing::NotRunning), "exited", false),
        // Nothing is left to hear an answer.
        (Some(Standing::Approval), "exited", false),
        (None, "exited", false),
    ] {
        member.standing = standing;
        // What it last did is over.
        for reported in [ActivityState::Idle, ActivityState::Working] {
            member.session.state = reported;
            let row = session_row(&member, None, Detail::Sparse, 0);
            assert_eq!(row["state"], says, "{standing:?}");
            assert_eq!(row.get("exited").is_some(), exited, "{standing:?}");
            let row = session_row(&member, None, Detail::Complete, 0);
            assert_eq!(row["exited"], true);
        }
        assert!(!cagents::agent_execution::topology::member_needs_attention(
            &member
        ));
    }
}

pub(in crate::control) fn live(session: Entry) -> Member {
    Member {
        session,
        exited: false,
        failure: None,
        active_at: None,
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing: None,
    }
}

fn remote_row(
    id: &str,
    title: &str,
    owner: cagents::device_trust::RowOwner,
) -> cagents::device_trust::ElsewhereRow {
    use cagents::device_trust::{DirectoryRow, ElsewhereRow, RowOwner, RowState};
    let session: TerminalId = id.parse().unwrap();
    let yours = matches!(owner, RowOwner::Yours(_));
    ElsewhereRow {
        row: DirectoryRow {
            session,
            lineage: Lineage(session),
            agent: yours.then(|| "51c3e8a2-0000-4000-8000-000000000002".parse().unwrap()),
            run: None,
            name: None,
            provider: Some("codex".into()),
            title: Some(title.into()),
            project: Some("api".into()),
            terminal: false,
            state: RowState::Working,
            owner,
            rest: None,
        },
        yours,
    }
}

/// A chat on a linked device says its cache is cold as one here does. A
/// device whose cagents tells nothing of it leaves the row as it was.
#[test]
fn a_linked_devices_chat_says_its_cache_is_cold() {
    use cagents::agent_execution::directory::GUESSED_TTL_MS;
    use cagents::device_trust::{
        DeviceSessions, RelayState, RowContext, RowOwner, RowRest, RowState,
    };

    let mut resting = remote_row(
        "3e81d0aa-0000-4000-8000-000000000001",
        "Port the parser",
        RowOwner::Person,
    );
    resting.row.state = RowState::Idle;
    let older = resting.clone();
    resting.row.rest = Some(RowRest {
        active_at: Some(60_000),
        context: Some(RowContext {
            tokens: 131_000,
            budget: None,
        }),
        cache: None,
    });
    let said = |row, now| {
        let mut directory = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: Vec::new(),
        };
        let devices = vec![DeviceSessions {
            device: "lab".into(),
            state: RelayState::Connected,
            rows: vec![row],
            left_out: 0,
        }];
        let elsewhere = Elsewhere::join(Ok(devices), &mut directory);
        let listing = Listing {
            program: "cagents",
            again: "cagents ls --all",
            widened: false,
            answerers_left_out: 0,
            elsewhere: &elsewhere,
            omitted_devices: &[],
        };
        sessions_human(&directory, &BTreeMap::new(), &listing, WIDE, now)
    };
    let (warm, cold) = (60_000 + GUESSED_TTL_MS - 1, 60_000 + GUESSED_TTL_MS);
    assert!(!said(resting.clone(), warm).contains("cache cold"));
    let human = said(resting, cold);
    assert!(human.contains("cache cold (131k tokens)"), "{human}");
    assert!(human.contains("active "), "{human}");
    let human = said(older, cold);
    assert!(!human.contains("cache cold"), "{human}");
    assert!(!human.contains("active "), "{human}");
}

/// `ls --all` names the computer each session runs on once any runs on a
/// linked device, by handles `send` and `agent` take as they are, and says
/// which devices it could not list. `--json` marks only the device's rows.
#[test]
fn sessions_on_linked_devices_list_with_their_device() {
    use cagents::device_trust::{DeviceSessions, RelayState, RowOwner, RowState};

    const MINE: &str = "7c0fba49-0000-4000-8000-000000000001";
    const SHARED: &str = "3e81d0aa-0000-4000-8000-000000000001";
    const UNNAMED: &str = "5d2e90c4-0000-4000-8000-000000000001";
    const SHELL: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    let mut here = entry();
    here.relation = Relation::Peer;
    here.delegation = None;
    here.view_scope = None;
    here.title = Some("Fix login".into());
    let caller = Lineage("00000000-0000-4000-8000-0000000000aa".parse().unwrap());
    let mut newer = remote_row(SHARED, "Port the parser", RowOwner::Other);
    newer.row.provider = Some("newcomer".into());
    newer.row.state = RowState::LeftRunning;
    // A chat whose provider the device could not name is no shell.
    let mut unnamed = remote_row(UNNAMED, "Tidy the docs", RowOwner::Person);
    unnamed.row.provider = None;
    unnamed.row.state = RowState::Unknown;
    let mut shell = remote_row(SHELL, "htop", RowOwner::Person);
    shell.row.provider = None;
    shell.row.terminal = true;
    shell.row.state = RowState::Unknown;
    let device = |name: &str, state, rows, left_out| DeviceSessions {
        device: name.into(),
        state,
        rows,
        left_out,
    };
    let devices = vec![
        device(
            "lab",
            RelayState::Connected,
            vec![
                remote_row(MINE, "Run the tests", RowOwner::Yours(caller)),
                newer.clone(),
                unnamed,
                shell,
                // One that runs here is never listed as the device's.
                remote_row(&here.id.to_string(), "Impostor", RowOwner::Person),
            ],
            2,
        ),
        device(
            "nas",
            RelayState::BackingOff {
                reason: "timed out".into(),
            },
            Vec::new(),
            0,
        ),
        device("older", RelayState::NeedsUpdate, Vec::new(), 0),
        device("rack", RelayState::Connected, vec![newer], 0),
        device("studio", RelayState::Connecting, Vec::new(), 0),
    ];
    let mut directory = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![live(here)],
    };
    let elsewhere = Elsewhere::join(Ok(devices), &mut directory);
    assert_eq!(directory.sessions.len(), 5);
    let listing = Listing {
        program: "cagents",
        again: "cagents ls --all",
        widened: false,
        answerers_left_out: 0,
        elsewhere: &elsewhere,
        omitted_devices: &[],
    };
    let human = sessions_human(&directory, &BTreeMap::new(), &listing, WIDE, 0);
    let table = human.split("\nhint:").next().unwrap();
    assert_eq!(
        table,
        [
            "SESSION       DEVICE     PROVIDER  STATE         CONTEXT",
            "lab:7c0fba49  lab        codex     working       \"Run the tests\"; [api]; my agent lab:51c3e8a2",
            "00000000      local      claude    waiting       \"Fix login\"; [Fixture]; /fixture/linked",
            "lab:3e81d0aa  lab, rack  newcomer  left running  \"Port the parser\"; [api]",
            "lab:5d2e90c4  lab        unknown   unknown       \"Tidy the docs\"; [api]",
            "aaaaaaaa      lab        shell     -             \"htop\"; [api]",
            "(+2 more chats and terminals on lab)",
            "(nas is out of reach, so what runs there isn't listed: timed out)",
            "(older needs a newer cagents before what runs there can be listed; update it with `cagents device update older`)",
            "(still connecting to studio, so what runs there isn't listed yet)",
        ]
        .join("\n"),
        "{human}"
    );
    // The device goes apart from a shell's ID, as `terminal` commands take it.
    let steps: String = human.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        steps
            .contains("`cagents --device DEVICE terminal snapshot SESSION` reads a device's shell"),
        "{human}"
    );
    // What a page leaves out is named as its rows would be.
    let page = Bounds { rows: 2, ..WIDE };
    let human = sessions_human(&directory, &BTreeMap::new(), &listing, page, 0);
    let more = human
        .lines()
        .find(|line| line.contains("+3 more"))
        .unwrap_or_else(|| panic!("{human}"));
    for state in ["left running 1", "shell 1", "unknown 1"] {
        assert!(more.contains(state), "{more}");
    }

    // A script is told the same of each device.
    let mut data = json!({});
    elsewhere.report(&mut data);
    assert_eq!(
        data,
        json!({ "devices": [
            { "device": "lab", "state": "listed", "left_out": 2 },
            { "device": "nas", "state": "unreachable", "reason": "timed out" },
            { "device": "older", "state": "needs_update" },
            { "device": "rack", "state": "listed" },
            { "device": "studio", "state": "connecting" },
        ] })
    );

    let rows = |selected: &[String]| {
        let data = listing_json_with(
            json!({}),
            &directory.sessions,
            None,
            selected,
            0,
            &elsewhere,
        );
        data["sessions"].as_array().unwrap().clone()
    };
    let full = rows(&[]);
    assert!(full[0].get("device").is_none(), "{}", full[0]);
    assert_eq!(
        full[1],
        json!({
            "id": MINE,
            "device": "lab",
            "relation": "child",
            "provider": "codex",
            "state": "working",
            "title": "Run the tests",
            "project": "api",
            "agent": "51c3e8a2-0000-4000-8000-000000000002"
        })
    );
    assert_eq!(full[2]["provider"], "newcomer");
    assert_eq!(full[2]["state"], "left_running");
    assert_eq!(full[2]["also_on"], json!(["rack"]));
    assert_eq!(full[3]["state"], "unknown");
    assert!(full[3].get("provider").is_none(), "{}", full[3]);
    assert_eq!(full[4]["surface"], "terminal");
    assert!(full[4].get("state").is_none(), "{}", full[4]);
    assert_eq!(
        rows(&["device".into(), "also_on".into()]),
        [
            json!({ "device": null, "also_on": null }),
            json!({ "device": "lab", "also_on": null }),
            json!({ "device": "lab", "also_on": ["rack"] }),
            json!({ "device": "lab", "also_on": null }),
            json!({ "device": "lab", "also_on": null }),
        ]
    );
}

/// A listing that leaves linked devices out ends with how much runs on each
/// and which it can't count; one of what needs attention lists it.
#[test]
fn a_listing_counts_what_runs_on_linked_devices() {
    use cagents::agent_execution::topology::SessionFilter;
    use cagents::device_trust::{DeviceSessions, RelayState, RowOwner, RowState};
    let row = |id: usize, state| {
        let id = format!("{id}c0fba49-0000-4000-8000-000000000001");
        let mut row = remote_row(&id, "Port the parser", RowOwner::Person);
        row.row.state = state;
        row
    };
    let device = |name: &str, state, rows, left_out| DeviceSessions {
        device: name.into(),
        state,
        rows,
        left_out,
    };
    let shared = row(3, RowState::Idle);
    let unreachable = |reason: &str| RelayState::BackingOff {
        reason: reason.into(),
    };
    let devices = vec![
        device("attic", unreachable("no route"), Vec::new(), 0),
        device(
            "lab",
            RelayState::Connected,
            vec![
                row(1, RowState::Question),
                row(2, RowState::Working),
                shared.clone(),
            ],
            0,
        ),
        device("nas", unreachable("timed out"), Vec::new(), 0),
        device("rack", RelayState::Connected, vec![shared], 2),
        device("studio", RelayState::Connecting, Vec::new(), 0),
        device("tower", RelayState::NeedsUpdate, Vec::new(), 0),
    ];
    let every = SessionFilter {
        provider: None,
        attention: false,
    };
    let read = |filter: SessionFilter, counted: bool| {
        let mut directory = Sessions {
            caller: None,
            scope: Scope::Project("/fixture/.git".into()),
            sessions: vec![live(Entry {
                relation: Relation::Peer,
                delegation: None,
                ..entry()
            })],
        };
        let mut elsewhere = Elsewhere::join(Ok(devices.clone()), &mut directory);
        if counted {
            elsewhere.count_only(&mut directory, filter);
        }
        let directory = filter.filter_sessions(directory);
        let listing = Listing {
            program: "cagents",
            again: "cagents ls",
            widened: false,
            answerers_left_out: 0,
            elsewhere: &elsewhere,
            omitted_devices: &[],
        };
        let human = sessions_human(&directory, &BTreeMap::new(), &listing, WIDE, 0);
        let mut data = json!({});
        elsewhere.report(&mut data);
        (human, data)
    };

    let (plain, data) = read(every, true);
    assert!(!plain.contains("Port the parser"), "{plain}");
    assert!(
        plain.contains(
            "\n(+5 more chats and terminals on linked computers: lab 3, rack 2)\n\
             (not counted, linked computers out of reach: attic, nas; still connecting: studio; on an older cagents: tower)\n"
        ),
        "{plain}"
    );
    assert!(
        plain.ends_with("`cagents ls --all` lists every project and linked computers"),
        "{plain}"
    );
    assert_eq!(
        data["devices"],
        json!([
            { "device": "attic", "state": "unreachable", "reason": "no route" },
            { "device": "lab", "state": "listed", "left_out": 3 },
            { "device": "nas", "state": "unreachable", "reason": "timed out" },
            { "device": "rack", "state": "listed", "left_out": 2 },
            { "device": "studio", "state": "connecting" },
            { "device": "tower", "state": "needs_update" },
        ])
    );

    let attention = SessionFilter {
        attention: true,
        ..every
    };
    let (waiting, _) = read(attention, false);
    assert!(waiting.contains("\nlab:1c0fba49"), "{waiting}");
    assert_eq!(waiting.matches("Port the parser").count(), 1, "{waiting}");
    assert!(
        waiting.contains("(nas is out of reach, so what runs there isn't listed: timed out)"),
        "{waiting}"
    );

    // Whose the rows a device had no room for are is unknown.
    let codex = SessionFilter {
        provider: Some(cagents::agent::Provider::Codex),
        ..every
    };
    let (counted, _) = read(codex, true);
    assert!(
        counted.contains(
            "(+3 more chats and terminals on linked computers: lab 3)\n(2 more on rack not looked at)\n"
        ),
        "{counted}"
    );
}

/// A listing without linked devices adds nothing for them, and one that
/// could not read them says so.
#[test]
fn a_listing_says_when_linked_devices_could_not_be_read() {
    let mut directory = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: Vec::new(),
    };
    let mut told = |devices| {
        let elsewhere = Elsewhere::join(devices, &mut directory);
        let mut data = json!({});
        elsewhere.report(&mut data);
        (data, elsewhere.notes(WIDE.width).collect::<Vec<_>>())
    };
    assert_eq!(told(Ok(Vec::new())), (json!({}), Vec::new()));
    assert_eq!(
        told(Err("timed out".into())),
        (
            json!({ "devices_unread": "timed out" }),
            vec!["(cannot tell what runs on linked devices: timed out)".to_owned()]
        )
    );
}

/// With nothing running here and a device out of reach, a listing still says
/// so, in no more columns than it has.
#[test]
fn an_empty_listing_still_says_which_devices_it_lacks() {
    use cagents::device_trust::{DeviceSessions, RelayState};
    let mut directory = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: Vec::new(),
    };
    let elsewhere = Elsewhere::join(
        Ok(vec![DeviceSessions {
            device: "lab".into(),
            state: RelayState::BackingOff {
                reason: "x".repeat(300),
            },
            rows: Vec::new(),
            left_out: 0,
        }]),
        &mut directory,
    );
    let listing = Listing {
        program: "cagents",
        again: "cagents ls --all",
        widened: false,
        answerers_left_out: 0,
        elsewhere: &elsewhere,
        omitted_devices: &[],
    };
    let bounds = Bounds {
        rows: 20,
        width: 80,
    };
    let human = sessions_human(&directory, &BTreeMap::new(), &listing, bounds, 0);
    let mut lines = human.lines();
    assert_eq!(lines.next(), Some("No live chats or terminals"));
    let note = lines.next().unwrap();
    assert!(note.starts_with("(lab is out of reach, "), "{note}");
    assert!(note.ends_with("…)") && note.chars().count() == 80, "{note}");
}

#[test]
fn a_prompt_cache_is_warm_until_it_likely_expires() {
    use cagents::agent_execution::directory::{PromptCache, TtlBasis, Warmth};
    let mut member = live(entry());
    assert_eq!(member.warmth(0), Warmth::Unknown);
    member.cache = Some(PromptCache {
        requested_at: 1_000,
        ttl_ms: 60_000,
        basis: TtlBasis::Reported,
        context_tokens: 50_000,
    });
    assert_eq!(member.warmth(60_999), Warmth::Warm);
    assert_eq!(member.warmth(61_000), Warmth::Cold);
    // Working keeps it warm; an exited session is reopened cold.
    member.session.state = ActivityState::Working;
    assert_eq!(member.warmth(120_000), Warmth::Warm);
    member.exited = true;
    assert_eq!(member.warmth(2_000), Warmth::Cold);
}

#[test]
fn lineage_context_keeps_the_frozen_entry_wire_layout_and_reports_cli_json() {
    use cagents::agent_execution::directory::{ChannelHome, Context};
    let mut caller = entry();
    let frozen = postcard::to_allocvec(&caller).unwrap();
    let home = ChannelHome {
        id: ChannelId::new(),
        repository: "/fixture/.git".into(),
    };
    caller.lineage_channel = Some(home.clone());
    assert_eq!(postcard::to_allocvec(&caller).unwrap(), frozen);
    let context = Context {
        sessions: Sessions {
            caller: Some(live(caller)),
            scope: Scope::All,
            sessions: vec![],
        },
        lineage_channel: Some(home.clone()),
    };
    let bytes = postcard::to_allocvec(&context).unwrap();
    let decoded: Context = postcard::from_bytes(&bytes).unwrap();
    assert!(
        decoded
            .sessions
            .caller
            .as_ref()
            .unwrap()
            .session
            .lineage_channel
            .is_none()
    );
    let sessions = decoded.into_sessions();
    // Its repository is the session's project, so it is not repeated.
    assert_eq!(
        session_row(sessions.caller.as_ref().unwrap(), None, Detail::Sparse, 0)["lineage_channel"],
        json!({ "id": home.id })
    );
}

#[test]
fn listing_json_states_each_fact_once() {
    let mut first = live(entry());
    first.account = Some(account(0.74, false));
    first.limit = Some(UsageLimit {
        summary: "Claude weekly limit reached".into(),
        reset: None,
        resets_at: Some(3 * 3600),
    });
    let mut second = live(Entry {
        id: "00000000-0000-4000-8000-000000000005".parse().unwrap(),
        lineage: Lineage("00000000-0000-4000-8000-000000000005".parse().unwrap()),
        relation: Relation::Peer,
        directory: Some("/fixture/linked/src".into()),
        view_scope: None,
        channel: Some(ChannelId::new()),
        channel_repository: Some("/fixture/.git".into()),
        title: None,
        ..entry()
    });
    second.account = first.account.clone();
    second.exited = true;
    second.active_at = Some(60_000);
    let data = listing_json(json!({ "scope": "All" }), [&first, &second], None, &[], 0);
    assert_eq!(
        data,
        json!({
            "scope": "All",
            "sessions": [
                {
                    "id": "00000000-0000-4000-8000-000000000001",
                    "relation": "child",
                    "provider": "claude",
                    "state": "limited",
                    "title": "review\n\u{1b}title",
                    "project": "Fixture",
                    "directory": "/fixture/linked",
                    "worktree_view": "/fixture/linked",
                    "lineage": "00000000-0000-4000-8000-000000000003",
                    "agent": "00000000-0000-4000-8000-000000000002",
                    "run": "00000000-0000-4000-8000-000000000004",
                    "run_state": "interrupted",
                    "account": "claude/system",
                    "limit": {"summary": "Claude weekly limit reached", "resets_at": 3 * 3600},
                },
                {
                    "id": "00000000-0000-4000-8000-000000000005",
                    "provider": "claude",
                    "state": "exited",
                    "project": "Fixture",
                    "directory": "/fixture/linked/src",
                    "worktree": "/fixture/linked",
                    "channel": second.session.channel,
                    "agent": "00000000-0000-4000-8000-000000000002",
                    "owner": "user",
                    "run": "00000000-0000-4000-8000-000000000004",
                    "run_state": "interrupted",
                    "account": "claude/system",
                    "active_at": 60,
                },
            ],
            // The account both run on, once, as whole percentages.
            "accounts": {"claude/system": {
                "label": "work",
                "status": "warning",
                "windows": [{
                    "window": "Weekly",
                    "left_percent": 74,
                    "resets_at": 3 * 3600,
                    "binding": true,
                }],
            }},
        })
    );
    // Selected fields alone, from every row, each stated in full: a
    // listing of a channel still names it, and a peer and a chat say so.
    let channel = second.session.channel;
    assert_eq!(
        listing_json(
            json!({}),
            [&first, &second],
            channel,
            &[
                "state".into(),
                "channel".into(),
                "relation".into(),
                "surface".into(),
                "failure".into(),
            ],
            0,
        ),
        json!({"sessions": [
            {
                "state": "limited",
                "channel": first.session.channel,
                "relation": "child",
                "surface": "chat",
                "failure": null,
            },
            {
                "state": "exited",
                "channel": channel,
                "relation": "peer",
                "surface": "chat",
                "failure": null,
            },
        ]})
    );
}

fn account(remaining: f32, stale: bool) -> SessionAccount {
    use cagents::account::{UsageStatus, UsageWindow, WindowKind, info::RemainingWindow};
    SessionAccount {
        id: "claude/system".parse().unwrap(),
        label: Some("work".into()),
        status: Some(UsageStatus::Warning),
        remaining: vec![RemainingWindow {
            window: UsageWindow {
                key: "weekly".into(),
                kind: WindowKind::Weekly,
                label: "Weekly".into(),
                used: 1.0 - remaining,
                resets_at: Some(3 * 3600),
                span_secs: None,
                binding: true,
            },
            remaining_fraction: remaining,
            reset_elapsed: false,
        }],
        stale,
        observed_at: None,
        ordinary_usage_allowed: None,
    }
}

#[test]
fn a_limited_session_reads_limited_with_its_reset_and_account() {
    let mut member = live(entry());
    member.failure = Some("Claude weekly limit reached · resets 3pm".into());
    member.limit = Some(UsageLimit {
        summary: "Claude weekly limit reached".into(),
        reset: Some("3pm".into()),
        resets_at: Some(3 * 3600),
    });
    member.account = Some(account(0.0, false));
    let human = list_wide(std::iter::once(Row::from(&member)), 3600 * 1000);
    let lines: Vec<&str> = human.lines().collect();
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["SESSION", "PROVIDER", "STATE", "ACCOUNT", "CONTEXT"]
    );
    let row = lines[1];
    assert!(row.contains(" limited  work "), "{row}");
    assert!(
        row.contains("resets in 2 hr; Claude weekly limit reached"),
        "{row}"
    );
    assert!(
        !row.contains("failed:"),
        "the limit already says what failed: {row}"
    );
    assert_eq!(
        lines[2..],
        [
            "(project Fixture at /fixture)",
            "",
            "PROVIDER  ACCOUNT  LEFT          RESETS",
            "claude    work     0% of Weekly  in 2 hr",
        ]
    );

    let value = session_json(&member, 0);
    assert_eq!(value["state"], "Limited");
    assert_eq!(value["limit"]["summary"], "Claude weekly limit reached");
    assert_eq!(value["limit"]["resets_at"], 3 * 3600);
    assert_eq!(value["account"]["id"], "claude/system");
    assert_eq!(value["account"]["remaining"][0]["remaining_fraction"], 0.0);
    assert_eq!(value["id"], json!(member.session.id));

    // Without a dated reading, the provider's own words date the reset.
    member.limit.as_mut().unwrap().resets_at = None;
    assert_eq!(
        limit_phrase(member.limit.as_ref().unwrap(), 0),
        "Claude weekly limit reached, resets 3pm"
    );
    member.limit = None;
    let value = session_json(&member, 0);
    assert_eq!(value["state"], "Waiting");
    assert!(value["limit"].is_null());
}

#[test]
fn an_account_phrase_says_when_its_reading_is_stale_or_missing() {
    assert_eq!(
        account_phrase(&account(0.42, true), 3600 * 1000),
        "claude work: 42% of Weekly left, resets in 2 hr (as last read; may be out of date)"
    );
    let mut unknown = account(0.42, false);
    unknown.remaining.clear();
    unknown.label = None;
    assert_eq!(
        account_phrase(&unknown, 0),
        "claude own login: usage limit unknown"
    );
    unknown.status = Some(cagents::account::UsageStatus::NeedsLogin);
    assert_eq!(
        account_phrase(&unknown, 0),
        "claude own login: needs sign-in"
    );
}

/// A phrase shows a label as a listing does, after its provider: a
/// newline or direction override in it neither ends the line nor turns
/// what follows around, and a long one is cut.
#[test]
fn an_account_phrase_shows_its_label_as_a_listing_does() {
    let mut labelled = account(0.42, false);
    labelled.remaining.clear();
    labelled.label = Some("team\n\u{202E}plan\u{200B}".into());
    assert_eq!(
        account_phrase(&labelled, 0),
        "claude team plan: usage limit unknown"
    );
    labelled.label = Some("Team plan shared with the design group".into());
    assert_eq!(
        account_phrase(&labelled, 0),
        "claude Team plan shared with t…: usage limit unknown"
    );
    labelled.label = Some("\u{200B} \t".into());
    assert_eq!(
        account_phrase(&labelled, 0),
        "claude own login: usage limit unknown"
    );
}

/// The account table names only accounts that need attention, and
/// none on a stale reading alone; `cagents account list` has the rest.
#[test]
fn only_accounts_that_need_attention_are_tabled() {
    use cagents::account::UsageStatus;
    let listed = |account: SessionAccount, limited: bool| {
        let mut member = live(entry());
        member.account = Some(account);
        if limited {
            member.limit = Some(UsageLimit {
                summary: "Claude usage limit reached".into(),
                reset: None,
                resets_at: None,
            });
        }
        let listed = list_human(
            std::iter::once(Row::from(&member)),
            None,
            None,
            None,
            WIDE,
            0,
        );
        (
            listed.text.contains("\nPROVIDER  ACCOUNT "),
            listed.accounts_left_out,
        )
    };
    let with = |status, stale| SessionAccount {
        status: Some(status),
        ..account(0.5, stale)
    };
    assert_eq!(
        listed(with(UsageStatus::Warning, false), false),
        (true, false)
    );
    assert_eq!(
        listed(with(UsageStatus::Warning, true), false),
        (false, true)
    );
    assert_eq!(listed(with(UsageStatus::Ok, false), false), (false, true));
    assert_eq!(
        listed(with(UsageStatus::NeedsLogin, true), false),
        (true, false)
    );
    assert_eq!(listed(with(UsageStatus::Ok, true), true), (true, false));

    // Neither a special allowance running out nor a shorter 5-hour limit next
    // to its end puts an account with a healthy main week in the table; only
    // the main week running low (or needing sign-in) does.
    let mut agy_special_only = SessionAccount {
        id: "agy/system".parse().unwrap(),
        label: Some("Antigravity".into()),
        status: Some(UsageStatus::Warning),
        remaining: vec![
            cagents::account::info::RemainingWindow {
                window: cagents::account::UsageWindow {
                    key: "agy:Gemini Models:gemini-weekly".into(),
                    kind: cagents::account::WindowKind::Scoped,
                    label: "Gemini Models · Weekly".into(),
                    used: 0.69,
                    resets_at: Some(6 * 86_400),
                    span_secs: Some(7 * 86_400),
                    binding: false,
                },
                remaining_fraction: 0.31,
                reset_elapsed: false,
            },
            cagents::account::info::RemainingWindow {
                window: cagents::account::UsageWindow {
                    key: "agy:Gemini Models:gemini-5h".into(),
                    kind: cagents::account::WindowKind::Scoped,
                    label: "Gemini Models · 5-hour".into(),
                    used: 0.25,
                    resets_at: Some(3 * 3600),
                    span_secs: Some(5 * 3600),
                    binding: false,
                },
                remaining_fraction: 0.75,
                reset_elapsed: false,
            },
            cagents::account::info::RemainingWindow {
                window: cagents::account::UsageWindow {
                    key: "agy:Claude and GPT models:3p-weekly".into(),
                    kind: cagents::account::WindowKind::Scoped,
                    label: "Claude and GPT models · Weekly".into(),
                    used: 1.0,
                    resets_at: Some(6 * 86_400),
                    span_secs: Some(7 * 86_400),
                    binding: false,
                },
                remaining_fraction: 0.0,
                reset_elapsed: false,
            },
        ],
        stale: false,
        observed_at: None,
        ordinary_usage_allowed: None,
    };
    assert_eq!(listed(agy_special_only.clone(), false), (false, true));

    // A critical shorter 5-hour limit still does not move a healthy-week
    // account into the pressing accounts table.
    agy_special_only.remaining[1].window.used = 0.94;
    agy_special_only.remaining[1].remaining_fraction = 0.06;
    assert_eq!(listed(agy_special_only.clone(), false), (false, true));

    // Once the main week itself runs low, the account is tabled.
    let mut low_week = agy_special_only.clone();
    low_week.remaining[0].window.used = 0.85;
    low_week.remaining[0].remaining_fraction = 0.15;
    assert_eq!(listed(low_week, false), (true, false));

    // Account phrases lead with the Gemini week for Gemini chats and switch
    // to the third-party pool's week for a chat on a Claude model.
    assert_eq!(
        account_phrase_for_model(
            &agy_special_only,
            Some(cagents::agent::Provider::Antigravity),
            Some("gemini-3.8-flash"),
            0,
        ),
        "agy Antigravity: 31% of Weekly left, resets in 6 days; 5-hour: 6% left, resets in 3 hr"
    );
    assert_eq!(
        account_phrase_for_model(
            &agy_special_only,
            Some(cagents::agent::Provider::Antigravity),
            Some("claude-sonnet-4-5"),
            0,
        ),
        "agy Antigravity: 0% of Claude and GPT models · Weekly left, resets in 6 days"
    );
}

#[test]
fn each_account_is_listed_once_after_the_rows_that_run_on_it() {
    let opaque = "claude/a84362d7-c93d-4130-af49-34e6fd23b531";
    let mut shared = account(0.06, false);
    shared.id = opaque.parse().unwrap();
    shared.label = None;
    let rows: Vec<Member> = (1..=3)
        .map(|index| {
            let mut session = entry();
            session.id = format!("{index}0000000-0000-4000-8000-000000000001")
                .parse()
                .unwrap();
            session.delegation = None;
            session.title = None;
            let mut member = live(session);
            member.account = Some(if index == 2 {
                account(0.73, false)
            } else {
                shared.clone()
            });
            member
        })
        .collect();
    let human = list_wide(rows.iter().map(Row::from), 3600 * 1000);
    let lines: Vec<&str> = human.lines().collect();
    assert!(
        lines[1].starts_with("10000000  claude    waiting  a84362d7  "),
        "{human}"
    );
    assert!(
        lines[2].starts_with("20000000  claude    waiting  work      "),
        "{human}"
    );
    // The table names each account as its rows do.
    assert_eq!(
        lines[4..],
        [
            "(project Fixture at /fixture)",
            "",
            "PROVIDER  ACCOUNT   LEFT           RESETS",
            "claude    a84362d7  6% of Weekly   in 2 hr",
            "claude    work      73% of Weekly  in 2 hr",
        ],
        "{human}"
    );
}

/// Every place that shows a name shows its provider, so two providers'
/// accounts may be called alike.
#[test]
fn an_unnamed_own_login_says_so_whoever_else_has_one() {
    let mut claude = account(0.5, false);
    claude.label = None;
    let mut codex = claude.clone();
    codex.id = "codex/system".parse().unwrap();
    let mut other = claude.clone();
    other.id = "codex/a84362d7-c93d-4130-af49-34e6fd23b531"
        .parse()
        .unwrap();
    let names = AccountNames::of(&[&claude, &codex, &other]);
    assert_eq!(names.name(&claude.id), "own login");
    assert_eq!(names.name(&codex.id), "own login");
    assert_eq!(names.name(&other.id), "a84362d7");
}

/// A label names its account, cut to a few columns; labels that would
/// read alike keep their keys beside them, and a blank one is no label.
#[test]
fn a_label_names_its_account_unless_it_would_read_as_another() {
    let with = |id: &str, label: Option<&str>| {
        let mut account = account(0.5, false);
        account.id = id.parse().unwrap();
        account.label = label.map(str::to_owned);
        account
    };
    let work = with("claude/a84362d7-c93d-4130-af49-34e6fd23b531", Some("work"));
    let also = with("claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11", Some("work"));
    let long = with(
        "claude/c9d2a4f1-1b2c-4d3e-8f4a-5b6c7d8e9f00",
        Some("Personal Max plan, shared with the team"),
    );
    let longer = with(
        "claude/d0e1f2a3-1b2c-4d3e-8f4a-5b6c7d8e9f00",
        Some("Personal Max plan, shared with family"),
    );
    let blank = with("claude/e1f2a3b4-1b2c-4d3e-8f4a-5b6c7d8e9f00", Some(" \t"));
    let key = with(
        "claude/f2a3b4c5-1b2c-4d3e-8f4a-5b6c7d8e9f00",
        Some("e1f2a3b4"),
    );
    let system = with("claude/system", Some("work (a84362d7)"));
    let names = AccountNames::of(&[&work, &also, &long, &longer, &blank, &key, &system]);
    assert_eq!(names.name(&work.id), "work (a84362d7)");
    assert_eq!(names.name(&also.id), "work (b31315e3)");
    // Cut to fit beside the key in as many columns as a label alone.
    assert_eq!(names.name(&long.id), "Personal Max… (c9d2a4f1)");
    assert_eq!(names.name(&longer.id), "Personal Max… (d0e1f2a3)");
    assert_eq!(names.name(&blank.id), "e1f2a3b4");
    assert_eq!(names.name(&key.id), "e1f2a3b4 (f2a3b4c5)");
    // A label that reads as another account's whole name gives way to
    // its key.
    assert_eq!(names.name(&system.id), "own login");

    let names = AccountNames::of(&[&work, &long]);
    assert_eq!(names.name(&work.id), "work");
    assert_eq!(names.name(&long.id), "Personal Max plan, shar…");

    // Wide characters are cut by the columns they take.
    let wide = with(
        "claude/a84362d7-c93d-4130-af49-34e6fd23b531",
        Some("研究チーム共有プランの長い名前"),
    );
    let names = AccountNames::of(&[&wide]);
    assert_eq!(names.name(&wide.id), "研究チーム共有プランの…");
}

/// An address that two providers' accounts share is whole for both. One that
/// two accounts of a provider share keeps enough of it to read beside what
/// tells them apart, however narrow the screen.
#[test]
fn a_shared_address_stays_readable() {
    let with = |id: &str| {
        let mut account = account(0.5, false);
        account.id = id.parse().unwrap();
        account.label = Some("me@example.org".into());
        account
    };
    let codex = with("codex/system");
    let claude = with("claude/d67d88ca-dded-45f9-882c-fd5d96064159");
    let names = AccountNames::of(&[&codex, &claude]);
    assert_eq!(names.name(&codex.id), "me@example.org");
    assert_eq!(names.name(&claude.id), "me@example.org");
    let own = with("claude/system");
    let names = AccountNames::within(&[&codex, &claude, &own], MIN_ACCOUNT_WIDTH);
    assert_eq!(names.name(&codex.id), "me@example.…");
    assert_eq!(names.name(&claude.id), "me@exampl… (d67d88ca)");
    assert_eq!(names.name(&own.id), "me@exampl… (own login)");
}

/// Characters that show nothing are left out, so two labels that look
/// alike are told apart, and whitespace reads as one space, not a gap
/// between columns.
#[test]
fn a_label_is_shown_as_it_reads() {
    let with = |id: &str, label: &str| {
        let mut account = account(0.5, false);
        account.id = id.parse().unwrap();
        account.label = Some(label.to_owned());
        account
    };
    let plain = with("claude/a84362d7-c93d-4130-af49-34e6fd23b531", "work");
    let hidden = with(
        "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11",
        "work\u{200B}",
    );
    let names = AccountNames::of(&[&plain, &hidden]);
    assert_eq!(names.name(&plain.id), "work (a84362d7)");
    assert_eq!(names.name(&hidden.id), "work (b31315e3)");
    let blank = with("claude/c9d2a4f1-1b2c-4d3e-8f4a-5b6c7d8e9f00", "\u{200B}");
    assert_eq!(AccountNames::of(&[&blank]).name(&blank.id), "c9d2a4f1");
}

#[test]
fn a_channel_lists_how_each_member_ended_and_when_it_last_worked() {
    let mut session = entry();
    session.relation = Relation::Peer;
    session.delegation = None;
    session.view_scope = None;
    session.title = None;
    let channel = "00000000-0000-4000-8000-0000000000c1".parse().unwrap();
    let exited = Member {
        session,
        exited: true,
        failure: Some("Claude usage limit reached · resets 3pm".into()),
        active_at: Some(0),
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing: None,
    };
    let mut members = Members {
        channel,
        caller: None,
        sessions: vec![exited],
    };
    let human = members_human(
        &members,
        0,
        "cagents",
        "cagents ls --channel",
        WIDE,
        12 * 60_000,
    );
    let row = human.lines().nth(1).unwrap();
    assert!(row.contains(" exited "), "{row}");
    assert!(row.contains("active 12 min ago; "), "{row}");
    assert!(
        row.contains("; failed: Claude usage limit reached · resets 3pm"),
        "{row}"
    );
    assert!(!row.contains("my channel"), "{row}");
    assert!(
        human.ends_with(&format!(
            "\n(project Fixture at /fixture; channel {channel})\n\
                 hint: `cagents transcript SESSION` reads one"
        )),
        "{human}"
    );

    let mut me = members.sessions[0].clone();
    me.session.relation = Relation::Myself;
    members.caller = Some(me);
    assert!(
        members_human(&members, 0, "cagents", "cagents ls --channel", WIDE, 0)
            .contains(&format!("; your channel {channel})\n"))
    );

    members.caller = None;
    members.sessions.clear();
    assert_eq!(
        members_human(&members, 0, "cagents", "cagents ls --channel", WIDE, 0),
        format!("No chats or terminals in channel {channel}")
    );
}

/// A listing that left out sessions of automations that answer permission
/// prompts says how many, and that `--all` lists them.
#[test]
fn a_listing_says_how_many_prompt_answering_sessions_it_left_out() {
    let channel: ChannelId = "00000000-0000-4000-8000-0000000000c1".parse().unwrap();
    let members = Members {
        channel,
        caller: None,
        sessions: Vec::new(),
    };
    assert_eq!(
        members_human(&members, 2, "cagents", "cagents ls --channel", WIDE, 0),
        format!(
            "No chats or terminals in channel {channel}\n\
                 hint: `cagents ls --channel --all` also lists 2 permission-answering agents"
        )
    );
    let directory = |scope| Sessions {
        caller: None,
        scope,
        sessions: vec![live(entry())],
    };
    let human = |program: &str, scope, left_out, bounds| {
        let listing = Listing {
            program,
            again: &format!("{program} ls"),
            widened: false,
            answerers_left_out: left_out,
            elsewhere: &Elsewhere::default(),
            omitted_devices: &[],
        };
        sessions_human(&directory(scope), &BTreeMap::new(), &listing, bounds, 0)
    };
    let hint = |human: String| human[human.find("hint:").unwrap()..].to_owned();
    assert_eq!(
        hint(human("cagents", Scope::All, 1, WIDE)),
        "hint: `cagents transcript SESSION` reads one; `cagents send SESSION MESSAGE` \
             messages one; `cagents work show 123` says who holds pull request 123; \
             `cagents ls --all` also lists 1 permission-answering agent"
    );
    // The daemon serves a directory's listing as its project's, and the
    // count is that project's, not every project's.
    assert!(
        hint(human("cagents", Scope::Project("/fixture".into()), 3, WIDE)).contains(
            "`cagents ls --all` lists every project, and this project's 3 \
                 permission-answering agents"
        )
    );
    assert!(
        !hint(human("cagents", Scope::Project("/fixture".into()), 0, WIDE))
            .contains("permission-answering")
    );

    // At the default width every line fits, also with a device named.
    // A hint breaks only between its steps, so a step can't: a channel's
    // fits named in full, but not also behind a device's name.
    let narrow = Bounds {
        rows: usize::MAX,
        width: 120,
    };
    let mut lines = vec![members_human(
        &members,
        12,
        "cagents",
        &format!("cagents ls --channel {channel}"),
        narrow,
        0,
    )];
    for program in ["cagents", "cagents --device fw16"] {
        lines.push(human(
            program,
            Scope::Project("/fixture".into()),
            12,
            narrow,
        ));
        lines.push(human(program, Scope::All, 12, narrow));
    }
    for text in lines {
        assert!(text.contains("12 permission-answering"), "{text}");
        for line in text.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= 120,
                "{line:?} in\n{text}"
            );
        }
    }
}

/// A daemon from before the count is read without it, and refuses only
/// what it can't do: list a channel's prompt-answering sessions.
#[test]
fn an_older_daemon_is_read_without_the_count() {
    let Err(refusal) = baseline_operation(Selection::Channel(None), true) else {
        panic!("an older daemon can't list a channel's prompt-answering sessions");
    };
    assert_eq!(refusal.kind, "unsupported");
    assert!(
        refusal
            .message
            .contains("service predates listing a channel's permission-answering agents."),
        "{}",
        refusal.message
    );
    assert!(matches!(
        baseline_operation(Selection::Channel(None), false),
        Ok(Operation::Members(None))
    ));
    assert!(matches!(
        baseline_operation(Selection::Scope(Scope::All), true),
        Ok(Operation::SessionsWithPlacement(Scope::All))
    ));
}

#[test]
fn readable_session_rows_keep_identity_and_delegation_context_without_repeating_scope() {
    let entry = entry();
    let before = serde_json::to_value(&entry).unwrap();
    let member = live(entry.clone());
    let human = list_wide(std::iter::once(Row::from(&member)), 0);
    let lines: Vec<&str> = human.lines().collect();
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["SESSION", "PROVIDER", "STATE", "CONTEXT"]
    );
    // The session and its agent share eight digits, so both are shown
    // until they differ.
    assert_eq!(
        lines[1],
        "00000000-0000-4000-8000-000000000001  claude    waiting  \
             \"review  title\"; linked; \
             user agent 00000000-0000-4000-8000-000000000002, run outcome unknown"
    );
    // The project is named once, with the checkout its directories are
    // relative to; the view is the session's own directory.
    assert_eq!(lines[2..], ["(project Fixture at /fixture)"]);
    for debug in ["Some(", "None", "Interrupted", "{ ", "_ms", "lineage"] {
        assert!(!human.contains(debug), "{human}");
    }
    assert!(!human.contains('\u{1b}'));
    assert_eq!(serde_json::to_value(&entry).unwrap(), before);
}

#[test]
fn rows_across_projects_name_their_own_and_place_directories_in_them() {
    let mut primary = entry();
    primary.directory = Some("/fixture".into());
    primary.view_scope = None;
    primary.delegation = None;
    primary.relation = Relation::Peer;
    primary.title = Some("x".repeat(80));
    let mut other = primary.clone();
    other.id = "10000000-0000-4000-8000-000000000001".parse().unwrap();
    other.project = Some("/other/.git".into());
    other.project_name = Some("Other".into());
    other.directory = Some("/other/.worktrees/fix".into());
    other.title = None;
    other.view_scope = Some(Placement::Worktree {
        repository: "/other/.git".into(),
        path: "/other/.worktrees/view".into(),
    });
    let rows = [live(primary), live(other)];
    let human = list_wide(rows.iter().map(Row::from), 0);
    let lines: Vec<&str> = human.lines().collect();
    assert_eq!(
        lines[1],
        format!(
            "00000000  claude    waiting  \"{}…\"; [Fixture]",
            "x".repeat(TITLE_WIDTH - 1)
        )
    );
    // With no one root to be relative to, directories are whole.
    assert_eq!(
        lines[2],
        "10000000  claude    waiting  [Other]; /other/.worktrees/fix; view /other/.worktrees/view"
    );
    assert_eq!(lines.len(), 3, "rows span projects, so none is named after");
}

#[test]
fn listings_end_with_the_commands_that_follow_from_them() {
    let mut me = live(entry());
    me.session.relation = Relation::Myself;
    me.session.channel = Some("00000000-0000-4000-8000-0000000000c1".parse().unwrap());
    me.session.delegation = None;
    let mut peer = live(entry());
    peer.session.id = "10000000-0000-4000-8000-000000000001".parse().unwrap();
    peer.session.relation = Relation::Peer;
    let directory = Sessions {
        caller: Some(me),
        scope: Scope::Project("/fixture/.git".into()),
        sessions: vec![peer],
    };
    let listed = sessions_wide(&directory, &BTreeMap::new(), "cagents", 0);
    assert!(
        listed.ends_with(
            "\nhint: `cagents transcript SESSION` reads one; \
                 `cagents send SESSION MESSAGE` messages one; \
                 `cagents work show 123` says who holds pull request 123; \
                 `cagents ls --all` lists every project"
        ),
        "{listed}"
    );

    let peers: Vec<&Member> = directory.sessions.iter().collect();
    let who = whoami_human(&directory, &peers, "cagents --device fw16", WIDE, 0);
    let rows: Vec<&str> = who.lines().skip(1).take(2).collect();
    assert!(rows[0].contains("; me"), "{who}");
    assert!(rows[1].starts_with("10000000"), "{who}");
    assert!(
        who.ends_with(
            "\nhint: `cagents --device fw16 transcript SESSION` reads one; \
                 `cagents --device fw16 send SESSION MESSAGE` messages one; \
                 `cagents --device fw16 work show 123` says who holds pull request 123; \
                 `cagents --device fw16 ls --channel` lists your channel, including chats that ended"
        ),
        "{who}"
    );

    // A plain shell has no conversation to read or message.
    let mut shell = directory.sessions[0].clone();
    shell.session.provider = None;
    let shells = Sessions {
        sessions: vec![shell],
        caller: None,
        scope: Scope::All,
    };
    assert!(!sessions_wide(&shells, &BTreeMap::new(), "cagents", 0).contains("hint:"));

    let outside = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: Vec::new(),
    };
    // With no one else listed, nothing follows but a wider listing.
    assert_eq!(
        whoami_human(&outside, &[], "cagents", WIDE, 0),
        "Not running inside a cagents chat or terminal"
    );
    assert_eq!(
        sessions_wide(&outside, &BTreeMap::new(), "cagents", 0),
        "No live chats or terminals"
    );
    let alone = Sessions {
        scope: Scope::Project("/fixture/.git".into()),
        ..outside
    };
    assert_eq!(
        sessions_wide(&alone, &BTreeMap::new(), "cagents", 0),
        "No live chats or terminals\nhint: `cagents ls --all` lists every project"
    );
}

/// A plain shell, as the caller or the owner of an agent. Every field
/// but its ID, relation and surface is cleared.
fn shell(id: &str, relation: Relation) -> Entry {
    let id = id.parse().unwrap();
    Entry {
        id,
        provider: None,
        surface: Surface::Terminal,
        state: ActivityState::Unknown,
        relation,
        delegation: None,
        title: None,
        directory: None,
        worktree: None,
        project: None,
        project_name: None,
        view_scope: None,
        lineage: Lineage(id),
        ..entry()
    }
}

#[test]
fn readable_sessions_empty_and_plain_shell_rows_are_explicit() {
    assert_eq!(
        list_wide(std::iter::empty(), 0),
        "No live chats or terminals"
    );
    // #5706: a terminal with no observed agent has no state, so a
    // listing of only the calling shell has no STATE column.
    let caller = live(shell(
        "00000000-0000-4000-8000-000000000001",
        Relation::Myself,
    ));
    assert_eq!(
        list_wide(std::iter::once(Row::from(&caller)), 0),
        "SESSION   PROVIDER  CONTEXT\n\
             00000000  shell     me"
    );
}

/// The calling shell, the shell that owns an agent, and an agent of
/// that shell whose provider has not said what it is doing.
fn shell_and_agent() -> [Member; 3] {
    let caller = live(shell(
        "51000000-0000-4000-8000-000000000011",
        Relation::Myself,
    ));
    let parent = live(shell(
        "52000000-0000-4000-8000-000000000012",
        Relation::Parent,
    ));
    let agent = live(Entry {
        id: "7c0fba49-0000-4000-8000-000000000001".parse().unwrap(),
        state: ActivityState::Unknown,
        relation: Relation::Peer,
        delegation: None,
        title: None,
        view_scope: None,
        directory: None,
        project: None,
        project_name: None,
        ..entry()
    });
    [caller, parent, agent]
}

/// #5706: beside agents, a live shell's STATE is `-` rather than
/// "unknown", which is kept for an agent whose provider has not said
/// what it is doing. An exited shell still says so.
#[test]
fn a_shells_state_is_blank_beside_agents() {
    let [caller, mut parent, agent] = shell_and_agent();
    let rows = |parent: &Member| list_wide([&caller, parent, &agent].into_iter().map(Row::from), 0);
    assert_eq!(
        rows(&parent),
        "SESSION   PROVIDER  STATE    CONTEXT\n\
             51000000  shell     -        me\n\
             52000000  shell     -        my parent\n\
             7c0fba49  claude    unknown"
    );
    parent.exited = true;
    assert_eq!(
        rows(&parent).lines().nth(2).unwrap(),
        "52000000  shell     exited   my parent"
    );
}

/// A shell's ID is shortened as a chat's is, to what `terminal` commands take:
/// longer where a listed one starts alike, and refused with every whole ID it
/// could mean where another terminal starts so.
#[test]
fn a_shells_short_id_names_only_it() {
    let ids: [TerminalId; 3] = [
        "9f005968-f15a-4000-8000-000000000001".parse().unwrap(),
        "9f005968-f15b-4000-8000-000000000002".parse().unwrap(),
        "9f005968-f15b-4000-8000-000000000003".parse().unwrap(),
    ];
    let shells = ids.map(|id| live(shell(&id.to_string(), Relation::Peer)));
    let shown = |shells: &[Member]| -> Vec<String> {
        list_wide(shells.iter().map(Row::from), 0)
            .lines()
            .skip(1)
            .map(|line| line.split_whitespace().next().unwrap().to_owned())
            .collect()
    };
    let named = |id: &str, among: &[TerminalId]| {
        super::super::channels::only_id(among.iter().copied(), id, "terminal")
    };
    let rows = shown(&shells[..2]);
    assert_eq!(rows, ["9f005968-f15a", "9f005968-f15b"]);
    for (row, id) in rows.iter().zip(ids) {
        assert_eq!(named(row, &ids[..2]).unwrap(), Some(id));
    }
    // One started since, or left out of the listing, shares the second's.
    let error = named(&rows[1], &ids).unwrap_err();
    assert_eq!(error.kind, "ambiguous");
    assert!(
        error.message.contains(&ids[1].to_string())
            && error.message.contains(&ids[2].to_string())
            && !error.message.contains(&ids[0].to_string()),
        "{}",
        error.message
    );
    assert_eq!(shown(&shells[..1]), ["9f005968"]);
}

/// #5706: `--json` leaves out a state a shell does not have, and
/// `--fields` states it as null, as with any other field a row lacks.
#[test]
fn a_shells_json_row_has_no_state() {
    let [caller, mut parent, agent] = shell_and_agent();
    parent.exited = true;
    assert_eq!(
        session_row(&caller, None, Detail::Sparse, 0),
        json!({
            "id": "51000000-0000-4000-8000-000000000011",
            "relation": "me",
            "surface": "terminal",
        })
    );
    assert_eq!(
        listing_json(
            json!({}),
            [&caller, &parent, &agent],
            None,
            &["state".into()],
            0
        ),
        json!({"sessions": [
            {"state": null},
            {"state": "exited"},
            {"state": "unknown"},
        ]})
    );
}

/// The caller's row says `me` whether or not an agent was observed in
/// it: a terminal with none may still run one.
#[test]
fn the_callers_row_is_me() {
    let [caller, ..] = shell_and_agent();
    let agent = live(Entry {
        relation: Relation::Myself,
        delegation: None,
        title: None,
        view_scope: None,
        directory: None,
        ..entry()
    });
    for me in [&caller, &agent] {
        assert_eq!(context(&Row::from(me), 8, false, None, 0), "me");
    }
}

/// Of a run that is not the caller's, only one that needs attention is
/// worth a word; the caller's own agents say which run state is whose.
#[test]
fn rows_say_whose_agent_runs_need_attention() {
    let row = |relation, state| {
        let mut entry = entry();
        entry.relation = relation;
        entry.title = None;
        entry.view_scope = None;
        entry.directory = None;
        entry.delegation.as_mut().unwrap().owner = Owner::Session(entry.lineage);
        entry.delegation.as_mut().unwrap().run_state = Some(state);
        let member = live(entry);
        context(&Row::from(&member), 8, false, None, 0)
    };
    assert_eq!(row(Relation::Peer, State::Succeeded), "");
    assert_eq!(row(Relation::Peer, State::Failed), "agent run failed");
    assert_eq!(
        row(Relation::Peer, State::Interrupted),
        "agent run outcome unknown"
    );
    assert_eq!(
        row(Relation::Parent, State::Waiting),
        "my parent, run waiting for input"
    );
    assert_eq!(
        row(Relation::Parent, State::Interrupted),
        "my parent, run outcome unknown"
    );
    assert_eq!(row(Relation::Parent, State::Running), "my parent");
    assert_eq!(
        row(Relation::Child, State::Succeeded),
        "my agent 00000000, run succeeded"
    );
}

#[test]
fn topology_and_rollup_human_format_nested_sessions_and_usage() {
    let mut lead = entry();
    lead.title = Some("Lead".into());
    lead.delegation = None;
    lead.state = ActivityState::Working;
    lead.project = Some(PathBuf::from("/repos/cagents"));
    lead.project_name = Some("cagents".into());
    lead.worktree = Some(PathBuf::from("/repos/cagents"));
    let mut lead_member = live(lead.clone());
    lead_member.context = Some(cagents::agent_execution::directory::ContextUsage {
        tokens: 40_000,
        budget: Some(200_000),
    });

    let mut worker = entry();
    worker.id = TerminalId::new();
    worker.title = Some("Worker".into());
    worker.state = ActivityState::Approval;
    worker.project = Some(PathBuf::from("/repos/cagents"));
    worker.project_name = Some("cagents".into());
    worker.worktree = Some(PathBuf::from("/repos/cagents/.worktrees/feat"));
    worker.delegation.as_mut().unwrap().owner = Owner::Session(lead.lineage);
    let mut worker_member = live(worker);
    worker_member.context = Some(cagents::agent_execution::directory::ContextUsage {
        tokens: 50_000,
        budget: Some(100_000),
    });

    let sessions = Sessions {
        caller: Some(lead_member),
        scope: Scope::All,
        sessions: vec![worker_member],
    };
    let tree = topology_human(&cagents::agent_execution::topology::build_topology(
        &sessions,
    ));
    assert!(tree.contains(
        "Chats and terminals: 2 total (1 working, 1 waiting, 0 idle, 0 exited; 1 delegated)"
    ));
    assert!(tree.contains("Lead"));
    assert!(tree.contains("└─ ") && tree.contains("Worker") && tree.contains("ctx 50.0k (50%)"));

    let rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup(&sessions),
        &BTreeMap::new(),
        &[],
    );
    assert!(rollup.contains("Total: 2 chats and terminals"));
    assert!(rollup.contains("ctx 90.0k (max 50%)"));
    assert!(rollup.contains("cagents"));
    assert!(rollup.contains("feat"));
}

#[test]
fn tree_and_rollup_show_control_characters_in_names_as_spaces() {
    let mut named = entry();
    named.title = Some("Fix\u{1b}[2Jit\u{9b}now".into());
    named.delegation = None;
    named.state = ActivityState::Approval;
    named.project = Some(PathBuf::from("/repos/cagents"));
    named.project_name = Some("cag\u{1b}ents".into());
    named.worktree = Some(PathBuf::from("/repos/cagents/.worktrees/fe\u{9b}at"));
    let mut member = live(named);
    member.request = Some(cagents::chat::RequestSummary {
        kind: cagents::chat::RequestKind::Approval,
        summary: "approve cargo test".into(),
        id: "req-1".into(),
        token: "tok-1".into(),
        quick: Vec::new(),
        asked_at_ms: None,
    });
    let sessions = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![member],
    };
    let tree = topology_human(&cagents::agent_execution::topology::build_topology(
        &sessions,
    ));
    let rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup(&sessions),
        &BTreeMap::new(),
        &[],
    );
    // In its own line and among the pending approvals.
    assert_eq!(tree.matches("Fix [2Jit now").count(), 2, "{tree}");
    assert!(rollup.contains("cag ents"), "{rollup}");
    assert!(rollup.contains("fe at"), "{rollup}");
    for shown in [tree, rollup] {
        assert!(!shown.contains(['\u{1b}', '\u{9b}']), "{shown:?}");
    }
}

#[test]
fn ls_grammar_accepts_provider_and_attention_filters_across_views() {
    use clap::Parser;
    let cli = cagents::control::grammar::Cli::try_parse_from([
        "cagents",
        "ls",
        "--provider",
        "claude",
        "--attention",
        "--tree",
    ])
    .expect("parse ls --provider claude --attention --tree");
    let cagents::control::grammar::TopCommand::Sessions(args) = cli.command else {
        panic!("expected Sessions command");
    };
    assert_eq!(args.provider, Some(cagents::agent::Provider::Claude));
    assert!(args.attention);
    assert!(args.tree);

    let cli = cagents::control::grammar::Cli::try_parse_from([
        "cagents",
        "ls",
        "--provider",
        "codex",
        "--rollup",
    ])
    .expect("parse ls --provider codex --rollup");
    let cagents::control::grammar::TopCommand::Sessions(args) = cli.command else {
        panic!("expected Sessions command");
    };
    assert_eq!(args.provider, Some(cagents::agent::Provider::Codex));
    assert!(!args.attention);
    assert!(args.rollup);
}

/// Each was taken and then ignored, so a flat or whole list came back.
#[test]
fn ls_refuses_a_channel_or_limit_its_view_cannot_follow() {
    use clap::Parser;
    for ignored in [
        ["--channel", "--tree"].as_slice(),
        &["--channel", "--rollup"],
        &["--tree", "--limit", "5"],
        &["--rollup", "--limit", "5"],
    ] {
        let words = ["cagents", "ls"].iter().chain(ignored);
        let Err(error) = cagents::control::grammar::Cli::try_parse_from(words) else {
            panic!("{ignored:?} was taken");
        };
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{ignored:?}"
        );
    }
}

#[test]
fn rollup_and_topology_human_surface_cold_caches_providers_accounts_and_blocks() {
    const HOUR_MS: u64 = 3_600_000;
    let now = 30 * HOUR_MS;
    let mut claude_entry = entry();
    claude_entry.id = TerminalId::new();
    claude_entry.provider = Some(cagents::agent::Provider::Claude);
    claude_entry.title = Some("Planner".into());
    claude_entry.delegation = None;
    claude_entry.state = ActivityState::Approval;
    claude_entry.project = Some(PathBuf::from("/repos/cagents"));
    claude_entry.project_name = Some("cagents".into());
    claude_entry.worktree = Some(PathBuf::from("/repos/cagents"));
    let mut claude_member = live(claude_entry);
    claude_member.request = Some(cagents::chat::RequestSummary {
        kind: cagents::chat::RequestKind::Approval,
        summary: "approve cargo test".into(),
        id: "req-1".into(),
        token: "tok-1".into(),
        quick: Vec::new(),
        asked_at_ms: None,
    });
    claude_member.account = Some(SessionAccount {
        id: "claude/system".parse().unwrap(),
        label: Some("work".into()),
        status: None,
        remaining: Vec::new(),
        stale: false,
        observed_at: None,
        ordinary_usage_allowed: None,
    });
    claude_member.cache = Some(cagents::agent_execution::directory::PromptCache {
        requested_at: now - 2 * HOUR_MS,
        ttl_ms: HOUR_MS,
        basis: cagents::agent_execution::directory::TtlBasis::Assumed,
        context_tokens: 180_000,
    });

    let mut codex_entry = entry();
    codex_entry.id = TerminalId::new();
    codex_entry.provider = Some(cagents::agent::Provider::Codex);
    codex_entry.title = Some("Reviewer".into());
    codex_entry.delegation = None;
    codex_entry.state = ActivityState::Idle;
    codex_entry.project = Some(PathBuf::from("/repos/cagents"));
    codex_entry.project_name = Some("cagents".into());
    codex_entry.worktree = Some(PathBuf::from("/repos/cagents"));
    let mut codex_member = live(codex_entry);
    codex_member.limit = Some(UsageLimit {
        summary: "5h limit reached".into(),
        reset: None,
        resets_at: None,
    });
    codex_member.account = Some(SessionAccount {
        id: "codex/system".parse().unwrap(),
        label: Some("personal".into()),
        status: None,
        remaining: Vec::new(),
        stale: false,
        observed_at: None,
        ordinary_usage_allowed: None,
    });

    let sessions = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![claude_member, codex_member],
    };

    let tree = topology_human(&cagents::agent_execution::topology::build_topology(
        &sessions,
    ));
    assert!(
        tree.contains("1 waiting, 1 limited, 0 idle, 0 exited; 0 delegated, 1 pending"),
        "expected a limited session among the states of the tree header:\n{tree}"
    );
    assert!(tree.contains("Pending approvals (1):"));
    let approval_line = tree
        .lines()
        .skip_while(|line| !line.starts_with("Pending approvals"))
        .nth(1)
        .expect("approval line");
    let full_id = sessions.sessions[0].session.id.to_string();
    let short_id = &full_id[..8];
    assert!(
        approval_line.starts_with(&format!("  {short_id} (")),
        "pending approval should use minimal unique prefix, got: {approval_line}"
    );
    assert!(
        !approval_line.contains(&full_id),
        "pending approval should not print raw 36-char UUID: {approval_line}"
    );

    // Colliding 8-char prefixes expand past the hyphen in both tree and pending approvals.
    let mut first = sessions.sessions[0].clone();
    first.session.id = "abcdef00-0000-4000-8000-000000000001".parse().unwrap();
    let mut second = sessions.sessions[1].clone();
    second.session.id = "abcdef00-1000-4000-8000-000000000002".parse().unwrap();
    let colliding_tree = topology_human(&cagents::agent_execution::topology::build_topology(
        &Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![first, second],
        },
    ));
    assert!(
        colliding_tree.contains("  abcdef00-0 ("),
        "{colliding_tree}"
    );
    assert!(
        colliding_tree.contains("abcdef00-1  codex"),
        "{colliding_tree}"
    );
    assert!(
        !colliding_tree.contains("abcdef00-0000-4000"),
        "{colliding_tree}"
    );

    let rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup_at(&sessions, now),
        &BTreeMap::new(),
        &[],
    );
    assert!(
        rollup.contains("1 cold cache (180.0k)"),
        "expected cold cache summary in rollup:\n{rollup}"
    );
    assert!(
        rollup.contains("Providers: claude 1, codex 1"),
        "expected provider breakdown in rollup:\n{rollup}"
    );
    assert!(
        rollup.contains("Accounts: personal 1, work 1"),
        "expected account breakdown in rollup:\n{rollup}"
    );
}

#[test]
fn rollup_human_shows_channel_titles_and_short_unique_ids() {
    let titled: ChannelId = "2d1a5c66-07b4-4c95-ae6c-dee2efafc907".parse().unwrap();
    let blank: ChannelId = "8f3b19a0-1234-4c95-ae6c-dee2efafc907".parse().unwrap();
    let unknown: ChannelId = "a4c901de-5678-4c95-ae6c-dee2efafc907".parse().unwrap();

    let session_in = |channel: ChannelId, state: ActivityState| {
        let mut session = entry();
        session.id = TerminalId::new();
        session.delegation = None;
        session.state = state;
        session.channel = Some(channel);
        session.project = Some(PathBuf::from("/repos/cagents"));
        session.project_name = Some("cagents".into());
        session.worktree = Some(PathBuf::from("/repos/cagents"));
        live(session)
    };

    let sessions = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![
            session_in(titled, ActivityState::Approval),
            session_in(blank, ActivityState::Working),
            session_in(unknown, ActivityState::Idle),
        ],
    };
    let titles = BTreeMap::from([(titled, "Rate limiter".to_owned()), (blank, String::new())]);
    let rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup(&sessions),
        &titles,
        &[],
    );

    assert!(
        rollup.contains("  Rate limiter (2d1a5c66)  1 chat or terminal  (1 waiting)"),
        "expected titled channel with short ID:\n{rollup}"
    );
    assert!(
        rollup.contains("  8f3b19a0  1 chat or terminal  (1 working)"),
        "expected empty-titled channel to fall back to short ID:\n{rollup}"
    );
    assert!(
        rollup.contains("  a4c901de  1 chat or terminal  (1 idle)"),
        "expected unknown channel to fall back to short ID:\n{rollup}"
    );
    for full in [titled, blank, unknown] {
        assert!(
            !rollup.contains(&full.to_string()),
            "expected abbreviated ID rather than full UUID {full}:\n{rollup}"
        );
    }
}

#[test]
fn rollup_human_disambiguates_colliding_channel_prefixes_and_sanitizes_titles() {
    let first: ChannelId = "2d1a5c66-07b4-4c95-ae6c-dee2efafc907".parse().unwrap();
    let second: ChannelId = "2d1a5c66-9999-4c95-ae6c-dee2efafc907".parse().unwrap();
    let long: ChannelId = "55aa1234-1111-4c95-ae6c-dee2efafc907".parse().unwrap();

    let session_in = |channel: ChannelId| {
        let mut session = entry();
        session.id = TerminalId::new();
        session.delegation = None;
        session.state = ActivityState::Working;
        session.channel = Some(channel);
        session.project = Some(PathBuf::from("/repos/cagents"));
        session.project_name = Some("cagents".into());
        session.worktree = Some(PathBuf::from("/repos/cagents"));
        live(session)
    };

    let long_title = "a".repeat(80);
    let sessions = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![session_in(first), session_in(second), session_in(long)],
    };
    let titles = BTreeMap::from([
        (first, "Rate\u{1b}[2Jlimiter\u{9b}now".to_owned()),
        (second, " \u{200b}\t ".to_owned()),
        (long, long_title.clone()),
    ]);
    let rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup(&sessions),
        &titles,
        &[],
    );

    assert!(
        rollup.contains("  Rate [2Jlimiter now (2d1a5c66-0)  1 chat or terminal  (1 working)"),
        "expected sanitized title and expanded unique prefix:\n{rollup}"
    );
    assert!(
        rollup.contains("  2d1a5c66-9  1 chat or terminal  (1 working)"),
        "expected invisible-only title to fall back to expanded unique prefix:\n{rollup}"
    );
    let expected_clipped = format!("{}…", "a".repeat(TITLE_WIDTH - 1));
    assert!(
        rollup.contains(&format!(
            "  {expected_clipped} (55aa1234-1)  1 chat or terminal  (1 working)"
        )),
        "expected long channel title clipped to TITLE_WIDTH:\n{rollup}"
    );
    assert!(!rollup.contains(&long_title), "{rollup}");
    assert!(
        !rollup.contains(['\u{1b}', '\u{9b}', '\u{200b}']),
        "{rollup:?}"
    );
}

#[test]
fn rollup_human_disambiguates_against_unlisted_workspace_and_directory_channels() {
    let listed: ChannelId = "2d1a5c66-07b4-4c95-ae6c-dee2efafc907".parse().unwrap();
    let unlisted_workspace: ChannelId = "2d1a5c66-9999-4c95-ae6c-dee2efafc907".parse().unwrap();
    let filtered_out: ChannelId = "2d1a5c66-07bb-4c95-ae6c-dee2efafc907".parse().unwrap();
    let clean: ChannelId = "55aa1234-1111-4c95-ae6c-dee2efafc907".parse().unwrap();
    let unlisted_pair_a: ChannelId = "9999aaaa-1111-4c95-ae6c-dee2efafc907".parse().unwrap();
    let unlisted_pair_b: ChannelId = "9999aaaa-1111-4c95-ae6c-dee2efafc908".parse().unwrap();

    let session_in = |channel: ChannelId, provider: cagents::agent::Provider| {
        let mut session = entry();
        session.id = TerminalId::new();
        session.delegation = None;
        session.provider = Some(provider);
        session.state = ActivityState::Working;
        session.channel = Some(channel);
        session.project = Some(PathBuf::from("/repos/cagents"));
        session.project_name = Some("cagents".into());
        session.worktree = Some(PathBuf::from("/repos/cagents"));
        live(session)
    };

    let model_channel = |id: ChannelId, title: &str, ordinal: u32| ModelChannel {
        id,
        repository: PathBuf::from("/repos/cagents/.git"),
        title: title.to_owned(),
        title_source: Default::default(),
        ordinal,
        checkout: None,
        internal: false,
        agent_title: None,
    };

    // Only `listed` appears in the rollup, while `unlisted_workspace` exists in
    // the workspace model with no active sessions and shares its 8-char prefix.
    let single = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![session_in(listed, cagents::agent::Provider::Claude)],
    };
    let titles = BTreeMap::from([
        (listed, "Rate limiter".to_owned()),
        (unlisted_workspace, "Empty channel".to_owned()),
    ]);
    let rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup(&single),
        &titles,
        &[],
    );
    assert!(
        rollup.contains("  Rate limiter (2d1a5c66-0)  1 chat or terminal  (1 working)"),
        "expected prefix expanded past unlisted workspace channel collision:\n{rollup}"
    );
    let model = WorkspaceModel {
        channels: vec![
            model_channel(listed, "Rate limiter", 1),
            model_channel(unlisted_workspace, "Empty channel", 2),
        ],
        ..WorkspaceModel::default()
    };
    assert_eq!(
        super::super::channels::channel_in(
            Some(&model),
            "2d1a5c66"
                .parse::<cagents::control::grammar::Handle<ChannelId>>()
                .unwrap(),
        )
        .unwrap_err()
        .kind,
        "ambiguous"
    );
    assert_eq!(
        super::super::channels::channel_in(
            Some(&model),
            "2d1a5c66-0"
                .parse::<cagents::control::grammar::Handle<ChannelId>>()
                .unwrap(),
        )
        .unwrap(),
        listed
    );

    // Even when the workspace model cannot be read (`channel_titles` empty),
    // channels filtered out of the session directory still disambiguate the
    // displayed rollup IDs.
    let unfiltered = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![
            session_in(listed, cagents::agent::Provider::Claude),
            session_in(filtered_out, cagents::agent::Provider::Codex),
        ],
    };
    let known = directory_channels(&unfiltered);
    let filtered = cagents::agent_execution::topology::SessionFilter {
        provider: Some(cagents::agent::Provider::Claude),
        attention: false,
    }
    .filter_sessions(unfiltered);
    let fallback_rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup(&filtered),
        &BTreeMap::new(),
        &known,
    );
    assert!(
        fallback_rollup.contains("  2d1a5c66-07b4  1 chat or terminal  (1 working)"),
        "expected prefix expanded past filtered-out directory channel collision:\n{fallback_rollup}"
    );

    // Collisions only among unlisted workspace channels do not inflate a
    // non-colliding displayed channel past the compact 8-char prefix.
    let clean_sessions = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: vec![session_in(clean, cagents::agent::Provider::Claude)],
    };
    let clean_titles = BTreeMap::from([
        (clean, "Clean".to_owned()),
        (unlisted_pair_a, "Dormant A".to_owned()),
        (unlisted_pair_b, "Dormant B".to_owned()),
    ]);
    let clean_rollup = rollup_human(
        &cagents::agent_execution::topology::build_rollup(&clean_sessions),
        &clean_titles,
        &[],
    );
    assert!(
        clean_rollup.contains("  Clean (55aa1234)  1 chat or terminal  (1 working)"),
        "expected non-colliding displayed channel to stay compact:\n{clean_rollup}"
    );
    let clean_model = WorkspaceModel {
        channels: vec![
            model_channel(clean, "Clean", 1),
            model_channel(unlisted_pair_a, "Dormant A", 2),
            model_channel(unlisted_pair_b, "Dormant B", 3),
        ],
        ..WorkspaceModel::default()
    };
    assert_eq!(
        super::super::channels::channel_in(
            Some(&clean_model),
            "55aa1234"
                .parse::<cagents::control::grammar::Handle<ChannelId>>()
                .unwrap(),
        )
        .unwrap(),
        clean
    );
}

#[test]
fn ls_watch_flag_parses_default_custom_and_rejects_zero() {
    let default_watch = Cli::try_parse_from(["cagents", "ls", "--watch"]).unwrap();
    let TopCommand::Sessions(args) = default_watch.command else {
        panic!("expected sessions command");
    };
    assert_eq!(args.watch, Some(2));

    let custom = Cli::try_parse_from([
        "cagents",
        "ls",
        "--rollup",
        "--watch",
        "5",
        "--all",
        "--attention",
    ])
    .unwrap();
    let TopCommand::Sessions(args) = custom.command else {
        panic!("expected sessions command");
    };
    assert_eq!(args.watch, Some(5));
    assert!(args.rollup);
    assert!(args.all);
    assert!(args.attention);

    let flag_followed_by_flag =
        Cli::try_parse_from(["cagents", "ls", "--tree", "--watch", "--all"]).unwrap();
    let TopCommand::Sessions(args) = flag_followed_by_flag.command else {
        panic!("expected sessions command");
    };
    assert_eq!(args.watch, Some(2));
    assert!(args.tree);
    assert!(args.all);

    assert!(Cli::try_parse_from(["cagents", "ls", "--watch", "0"]).is_err());
}

#[test]
fn watch_loop_deduplicates_frames_in_tty_and_non_tty_human_modes() {
    let snapshots = [
        CommandOutput {
            command: "sessions",
            data: Value::Null,
            human: "frame one".to_owned(),
        },
        CommandOutput {
            command: "sessions",
            data: Value::Null,
            human: "frame one".to_owned(),
        },
        CommandOutput {
            command: "sessions",
            data: Value::Null,
            human: "frame two".to_owned(),
        },
    ];

    // TTY clears screen and renders header on each change, skipping duplicates.
    let mut tty_buf = Vec::new();
    let index = std::cell::Cell::new(0usize);
    let mut sleeps = Vec::new();
    watch_loop(
        || {
            let i = index.get();
            let out = CommandOutput {
                command: snapshots[i].command,
                data: snapshots[i].data.clone(),
                human: snapshots[i].human.clone(),
            };
            index.set(i + 1);
            Ok(out)
        },
        &mut tty_buf,
        WatchOptions {
            interval: Duration::from_secs(3),
            json_output: false,
            clear_screen: true,
        },
        |duration| {
            sleeps.push(duration);
            index.get() < snapshots.len()
        },
    )
    .unwrap();
    let tty_out = String::from_utf8(tty_buf).unwrap();
    assert_eq!(sleeps.len(), 3);
    assert_eq!(tty_out.matches("\x1b[2J\x1b[H").count(), 2, "{tty_out:?}");
    assert!(tty_out.contains("Watching chats and terminals every 3s (Ctrl-C to stop)"));
    assert!(tty_out.contains("frame one"));
    assert!(tty_out.contains("frame two"));

    // Non-TTY emits clean separator only when snapshot changes.
    let mut pipe_buf = Vec::new();
    let index = std::cell::Cell::new(0usize);
    watch_loop(
        || {
            let i = index.get();
            let out = CommandOutput {
                command: snapshots[i].command,
                data: snapshots[i].data.clone(),
                human: snapshots[i].human.clone(),
            };
            index.set(i + 1);
            Ok(out)
        },
        &mut pipe_buf,
        WatchOptions {
            interval: Duration::from_secs(2),
            json_output: false,
            clear_screen: false,
        },
        |_| index.get() < snapshots.len(),
    )
    .unwrap();
    let pipe_out = String::from_utf8(pipe_buf).unwrap();
    assert_eq!(pipe_out, "frame one\n---\nframe two\n");
}

#[test]
fn watch_loop_emits_deduplicated_ndjson_and_handles_broken_pipe() {
    let frames = [
        json!({"scope": "all", "sessions": [{"id": "a"}]}),
        json!({"scope": "all", "sessions": [{"id": "a"}]}),
        json!({"scope": "all", "sessions": [{"id": "a"}, {"id": "b"}]}),
    ];
    let mut buf = Vec::new();
    let index = std::cell::Cell::new(0usize);
    watch_loop(
        || {
            let i = index.get();
            let data = frames[i].clone();
            index.set(i + 1);
            Ok(CommandOutput {
                command: "sessions",
                data,
                human: String::new(),
            })
        },
        &mut buf,
        WatchOptions {
            interval: Duration::from_secs(1),
            json_output: true,
            clear_screen: false,
        },
        |_| index.get() < frames.len(),
    )
    .unwrap();
    let text = String::from_utf8(buf).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    let first: Value = serde_json::from_str(lines[0]).unwrap();
    let second: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(first["ok"], true);
    assert_eq!(first["command"], "sessions");
    assert_eq!(first["data"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(second["data"]["sessions"].as_array().unwrap().len(), 2);

    struct BrokenPipeWriter;
    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut broken = BrokenPipeWriter;
    watch_loop(
        || {
            Ok(CommandOutput {
                command: "sessions",
                data: json!({"scope": "all"}),
                human: "hi".to_owned(),
            })
        },
        &mut broken,
        WatchOptions {
            interval: Duration::from_secs(1),
            json_output: true,
            clear_screen: false,
        },
        |_| true,
    )
    .unwrap();
}

#[test]
fn watch_suppresses_ansi_clear_screen_on_dumb_or_empty_term() {
    assert!(supports_clear_screen(true, Some("xterm-256color")));
    assert!(supports_clear_screen(true, Some("vt100")));
    assert!(!supports_clear_screen(true, Some("dumb")));
    assert!(!supports_clear_screen(true, Some("DUMB")));
    assert!(!supports_clear_screen(true, Some(" dumb ")));
    assert!(!supports_clear_screen(true, Some("")));
    assert!(!supports_clear_screen(true, Some("   ")));
    assert!(!supports_clear_screen(true, None));
    assert!(!supports_clear_screen(false, Some("xterm-256color")));

    for term in [Some("dumb"), Some(""), None] {
        let snapshots = ["frame one", "frame two"];
        let mut buf = Vec::new();
        let index = std::cell::Cell::new(0usize);
        watch_loop(
            || {
                let i = index.get();
                index.set(i + 1);
                Ok(CommandOutput {
                    command: "sessions",
                    data: Value::Null,
                    human: snapshots[i].to_owned(),
                })
            },
            &mut buf,
            WatchOptions {
                interval: Duration::from_secs(2),
                json_output: false,
                clear_screen: supports_clear_screen(true, term),
            },
            |_| index.get() < snapshots.len(),
        )
        .unwrap();
        let rendered = String::from_utf8(buf).unwrap();
        assert!(
            !rendered.contains('\x1b'),
            "term={term:?} must not emit ANSI escapes: {rendered:?}"
        );
        assert_eq!(rendered, "frame one\n---\nframe two\n", "term={term:?}");
    }

    let mut tty_buf = Vec::new();
    watch_loop(
        || {
            Ok(CommandOutput {
                command: "sessions",
                data: Value::Null,
                human: "frame one".to_owned(),
            })
        },
        &mut tty_buf,
        WatchOptions {
            interval: Duration::from_secs(2),
            json_output: false,
            clear_screen: supports_clear_screen(true, Some("xterm-256color")),
        },
        |_| false,
    )
    .unwrap();
    let tty_rendered = String::from_utf8(tty_buf).unwrap();
    assert!(
        tty_rendered.starts_with("\x1b[2J\x1b[HWatching chats and terminals every 2s"),
        "{tty_rendered:?}"
    );
}

#[test]
fn account_column_shrinks_to_keep_titles_readable_at_100_and_120_columns() {
    const MINUTE: u64 = 60_000;
    let now = 1_800_000_000_000;
    let email = |name: &str, suffix: &str| SessionAccount {
        id: format!("claude/a84362d7-c93d-4130-af49-34e6fd23b5{suffix}")
            .parse()
            .unwrap(),
        label: Some(format!("{name}.engineering@company-domain.example")),
        status: Some(cagents::account::UsageStatus::Ok),
        ..account(0.8, false)
    };
    let make_row = |id: &str, title: &str, account: SessionAccount, failure: Option<&str>| {
        let mut session = entry();
        session.id = id.parse().unwrap();
        session.lineage = Lineage(session.id);
        session.relation = Relation::Peer;
        session.delegation = None;
        session.view_scope = None;
        session.title = Some(title.into());
        session.state = if failure.is_some() {
            ActivityState::Idle
        } else {
            ActivityState::Working
        };
        let mut member = live(session);
        member.account = Some(account);
        member.active_at = Some(now - 5 * MINUTE);
        member.failure = failure.map(str::to_owned);
        member
    };
    let rows = [
        make_row(
            "11111111-0000-4000-8000-000000000001",
            "Fix authentication middleware timeout on slow proxies",
            email("alice", "01"),
            Some("provider exited with status 1 while running test suite"),
        ),
        make_row(
            "22222222-0000-4000-8000-000000000002",
            "Refactor billing ledger reconciliation worker",
            email("bob", "02"),
            None,
        ),
    ];

    for width in [100, 120] {
        let rendered = list_human(
            rows.iter().map(Row::from),
            None,
            None,
            None,
            Bounds { rows: 20, width },
            now,
        )
        .text;
        let table_lines: Vec<&str> = rendered
            .lines()
            .take_while(|line| !line.starts_with('('))
            .collect();
        for line in &table_lines {
            assert!(
                line.width() <= width,
                "width={width}: line exceeded budget ({}): {line}\n{rendered}",
                line.width()
            );
        }
        // ACCOUNT shrank from LABEL_WIDTH (24) rather than starving CONTEXT.
        assert!(
            !rendered.contains("alice.engineering@compa"),
            "width={width}: ACCOUNT should shrink before starving CONTEXT:\n{rendered}"
        );
        // Both rows keep a readable title (>= READABLE_TITLE_WIDTH) and their age.
        let first_row = table_lines[1];
        assert!(
            first_row.contains("\"Fix authentication middleware"),
            "width={width}: first title was crushed:\n{rendered}"
        );
        assert!(
            first_row.contains("active 5 min ago"),
            "width={width}: age was dropped:\n{rendered}"
        );
        let second_row = table_lines[2];
        assert!(
            second_row.contains("\"Refactor billing ledger reconc"),
            "width={width}: second title was crushed:\n{rendered}"
        );
        assert!(
            second_row.contains("active 5 min ago"),
            "width={width}: age was dropped:\n{rendered}"
        );
        if width == 120 {
            assert!(
                first_row.contains("failed: provider"),
                "width=120: shortened reason should fit beside readable title + age:\n{rendered}"
            );
        }
    }
}

#[test]
fn reason_yields_before_crushing_readable_title_and_never_drops_age() {
    let parts = || {
        vec![
            Part::Title("Implement the new authentication middleware".into()),
            Part::Essential("active 5 min ago".into()),
            Part::Reason("needs (waiting 3m): Run cargo test --workspace".into()),
            Part::Optional(Rank::Project, "[backend]".into()),
        ]
    };
    // Room 70: readable title (>= 32 chars) + age + a cleanly clipped reason,
    // without crushing the title.
    let at_70 = fitted(parts(), 70);
    assert!(at_70.width() <= 70, "{at_70}");
    assert!(
        at_70.starts_with(
            "\"Implement the new authentication…\"; active 5 min ago; needs (waiting…"
        ),
        "{at_70}"
    );

    // Room 58: only 4 columns would remain for Reason (< MIN_SHORT_REASON_WIDTH),
    // so Reason is dropped cleanly instead of leaving a useless stub or crushing Title.
    let at_58 = fitted(parts(), 58);
    assert!(at_58.width() <= 58, "{at_58}");
    assert!(
        at_58.contains("active 5 min ago") && !at_58.contains("needs"),
        "{at_58}"
    );
    assert!(
        at_58.starts_with("\"Implement the new authentication midd…\""),
        "{at_58}"
    );

    // Room 45: narrower than readable title + age (52). Reason drops first, age
    // stays intact, and Title uses all remaining width (25 cols > MIN_TITLE_WIDTH).
    let at_45 = fitted(parts(), 45);
    assert!(at_45.width() <= 45, "{at_45}");
    assert!(
        at_45.ends_with("\"; active 5 min ago") && !at_45.contains("needs"),
        "{at_45}"
    );
    assert!(at_45.starts_with("\"Implement the new authe"), "{at_45}");
}

#[test]
fn linked_devices_mode_includes_counts_or_notes_each_listing() {
    let base = || SessionsArgs {
        all: false,
        project: None,
        channel: None,
        limit: None,
        tree: false,
        rollup: false,
        provider: None,
        attention: false,
        watch: None,
        fields: FieldsArgs::default(),
    };
    // `--attention` checks linked computers by default in both human and JSON modes.
    let attention = SessionsArgs {
        attention: true,
        ..base()
    };
    assert_eq!(
        linked_devices_mode(&attention, false, true),
        LinkedDevices::Include
    );
    assert_eq!(
        linked_devices_mode(&attention, false, false),
        LinkedDevices::Include
    );
    // Restricted by `--device`, `--project`, `--tree`, or `--rollup`: never queries Elsewhere to include.
    assert_eq!(
        linked_devices_mode(&attention, true, true),
        LinkedDevices::Skip
    );
    assert_eq!(
        linked_devices_mode(
            &SessionsArgs {
                project: Some(PathBuf::from("shop")),
                ..attention.clone()
            },
            false,
            true,
        ),
        LinkedDevices::Skip
    );
    assert_eq!(
        linked_devices_mode(
            &SessionsArgs {
                tree: true,
                ..attention.clone()
            },
            false,
            true,
        ),
        LinkedDevices::NoteOmitted
    );
    assert_eq!(
        linked_devices_mode(
            &SessionsArgs {
                rollup: true,
                ..attention
            },
            false,
            true,
        ),
        LinkedDevices::NoteOmitted
    );

    // Plain `ls` counts what runs on linked computers, and a project's listing leaves them out.
    for human in [true, false] {
        assert_eq!(
            linked_devices_mode(&base(), false, human),
            LinkedDevices::Count
        );
        assert_eq!(
            linked_devices_mode(
                &SessionsArgs {
                    project: Some(PathBuf::from("shop")),
                    ..base()
                },
                false,
                human,
            ),
            LinkedDevices::Skip
        );
    }
    // Selected fields print this computer's rows alone.
    assert_eq!(
        linked_devices_mode(
            &SessionsArgs {
                fields: FieldsArgs {
                    fields: vec!["id".into()]
                },
                ..base()
            },
            false,
            false,
        ),
        LinkedDevices::Skip
    );

    // `--all --tree` and `--all --rollup` note omitted linked computers in human mode.
    assert_eq!(
        linked_devices_mode(
            &SessionsArgs {
                all: true,
                tree: true,
                ..base()
            },
            false,
            true,
        ),
        LinkedDevices::NoteOmitted
    );
    assert_eq!(
        linked_devices_mode(
            &SessionsArgs {
                all: true,
                rollup: true,
                ..base()
            },
            false,
            true,
        ),
        LinkedDevices::NoteOmitted
    );
    assert_eq!(
        linked_devices_mode(
            &SessionsArgs {
                all: true,
                ..base()
            },
            false,
            true,
        ),
        LinkedDevices::Include
    );
}

#[test]
fn attention_filter_surfaces_linked_computer_waiting_and_failed_chats() {
    use cagents::device_trust::{
        DeviceSessions, DirectoryRow, ElsewhereRow, RelayState, RowOwner, RowState,
    };

    let row = |id: &str, title: &str, state: RowState| ElsewhereRow {
        row: DirectoryRow {
            session: id.parse().unwrap(),
            lineage: Lineage(id.parse().unwrap()),
            terminal: false,
            name: None,
            provider: Some("claude".into()),
            title: Some(title.into()),
            project: Some("api".into()),
            state,
            owner: RowOwner::Person,
            agent: None,
            run: None,
            rest: None,
        },
        yours: false,
    };
    let devices = vec![DeviceSessions {
        device: "fw16".into(),
        state: RelayState::Connected,
        rows: vec![
            row(
                "11111111-0000-4000-8000-000000000001",
                "Approve migration",
                RowState::Approval,
            ),
            row(
                "22222222-0000-4000-8000-000000000002",
                "Broken deploy",
                RowState::Failed,
            ),
            row(
                "33333333-0000-4000-8000-000000000003",
                "Quiet idle chat",
                RowState::Idle,
            ),
        ],
        left_out: 0,
    }];
    let mut directory = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: Vec::new(),
    };
    let elsewhere = Elsewhere::join(Ok(devices), &mut directory);
    let filtered = cagents::agent_execution::topology::SessionFilter {
        provider: None,
        attention: true,
    }
    .filter_sessions(directory);
    let rendered = sessions_human(
        &filtered,
        &BTreeMap::new(),
        &Listing {
            program: "cagents",
            again: "cagents ls --attention",
            widened: false,
            answerers_left_out: 0,
            elsewhere: &elsewhere,
            omitted_devices: &[],
        },
        WIDE,
        0,
    );
    assert!(rendered.contains("fw16:11111111"), "{rendered}");
    assert!(rendered.contains("Approve migration"), "{rendered}");
    assert!(rendered.contains("fw16:22222222"), "{rendered}");
    assert!(rendered.contains("Broken deploy"), "{rendered}");
    assert!(!rendered.contains("Quiet idle chat"), "{rendered}");
    assert!(
        !rendered.contains("No live chats or terminals"),
        "{rendered}"
    );
}

#[test]
fn omitted_linked_computers_note_appears_for_plain_widened_tree_and_rollup() {
    let omitted = vec!["fw16".to_owned(), "devx".to_owned()];

    // Empty local listing with linked computers omitted still tells the user.
    let empty = Sessions {
        caller: None,
        scope: Scope::All,
        sessions: Vec::new(),
    };
    let widened_empty = sessions_human(
        &empty,
        &BTreeMap::new(),
        &Listing {
            program: "cagents",
            again: "cagents ls",
            widened: true,
            answerers_left_out: 0,
            elsewhere: &Elsewhere::default(),
            omitted_devices: &omitted,
        },
        Bounds {
            rows: 20,
            width: 120,
        },
        0,
    );
    assert!(
        widened_empty.contains("(linked computers omitted: devx, fw16)"),
        "{widened_empty}"
    );
    assert!(
        widened_empty.contains("`cagents ls --all` also lists linked computers"),
        "{widened_empty}"
    );

    // Project-scoped listing combines project + linked computers in the hint.
    let project_dir = Sessions {
        caller: None,
        scope: Scope::Project(PathBuf::from("/fixture/.git")),
        sessions: vec![live(entry())],
    };
    let project_plain = sessions_human(
        &project_dir,
        &BTreeMap::new(),
        &Listing {
            program: "cagents",
            again: "cagents ls",
            widened: false,
            answerers_left_out: 0,
            elsewhere: &Elsewhere::default(),
            omitted_devices: &omitted[..1],
        },
        Bounds {
            rows: 20,
            width: 120,
        },
        0,
    );
    assert!(
        project_plain.contains("(linked computer omitted: fw16)"),
        "{project_plain}"
    );
    assert!(
        project_plain.contains("`cagents ls --all` lists every project and linked computers"),
        "{project_plain}"
    );

    // `--all --tree` and `--all --rollup` append a direct note naming `cagents ls --all`.
    let tree = append_omitted_devices(
        topology_human_at(
            &cagents::agent_execution::topology::build_topology(&empty),
            0,
        ),
        &omitted,
        "cagents",
    );
    assert!(
        tree.contains(
            "(linked computers omitted: devx, fw16; `cagents ls --all` lists linked computers)"
        ),
        "{tree}"
    );
    let rollup = append_omitted_devices(
        rollup_human(
            &cagents::agent_execution::topology::build_rollup_at(&empty, 0),
            &BTreeMap::new(),
            &[],
        ),
        &omitted[..1],
        "cagents",
    );
    assert!(
        rollup
            .contains("(linked computer omitted: fw16; `cagents ls --all` lists linked computers)"),
        "{rollup}"
    );

    // Control-only or invisible-only device names produce no note rather than a blank list.
    let blank_names = vec!["\n\t\u{200b}\u{202e}".to_owned(), "   ".to_owned()];
    assert_eq!(
        omitted_devices_note(&blank_names, Some("cagents"), None),
        None
    );
    let mixed_names = vec!["\n\u{200b}".to_owned(), "fw16\u{202e}\n".to_owned()];
    assert_eq!(
        omitted_devices_note(&mixed_names, None, None).as_deref(),
        Some("(linked computer omitted: fw16)")
    );

    // Local trust-file discovery returns only allowed links and fails open when absent.
    let dir = tempfile::tempdir().unwrap();
    let trust = dir.path().join("device-trust.json");
    assert!(locally_linked_devices_at(&trust).is_empty());
    std::fs::write(
        &trust,
        r#"{"links":[{"device":"fw16","agents_allowed":true},{"device":"denied","agents_allowed":false},{"device":"devx","agents_allowed":true}]}"#,
    )
    .unwrap();
    assert_eq!(locally_linked_devices_at(&trust), vec!["fw16", "devx"]);
}
