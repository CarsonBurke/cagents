use super::*;
use crate::account::history::{AccountHistory, Point};
use crate::chat::pricing::{Context, Response, Speed};
use crate::usage::store::{Conversation, Progress, Reported};

const DAY: i64 = 86_400_000;
const SHOP: &str = "/none/shop";
const CART: &str = "/none/shop/.worktrees/cart";
const SITE: &str = "/none/site";
const OPUS: &str = "claude-opus-5-6";
const SONNET: &str = "claude-sonnet-5-6";

/// Records output of which a million tokens cost 20 dollars with
/// [`OPUS`], half that with [`SONNET`], and have no price with another.
#[derive(Default)]
struct Record(Recorded);

fn number<T: PartialEq>(names: &mut HashMap<i64, T>, name: T) -> i64 {
    if let Some((id, _)) = names.iter().find(|(_, known)| **known == name) {
        return *id;
    }
    let id = names.len() as i64;
    names.insert(id, name);
    id
}

impl Record {
    fn new() -> Self {
        let mut record = Self::default();
        record.0.progress = Progress {
            at_ms: Some(100 * DAY),
            ..Progress::default()
        };
        record
    }

    fn chat(&mut self, session: &str, hosted: bool) -> i64 {
        number(
            &mut self.0.conversations,
            Conversation {
                provider: Provider::Claude,
                session: session.into(),
                hosted,
                counted: true,
                helpers: 0,
            },
        )
    }

    fn used(&mut self, chat: i64, at_ms: i64, folder: &str, model: &str, output: u64) -> &mut Row {
        let account = number(&mut self.0.accounts, "claude:/home".to_owned());
        let directory = number(&mut self.0.directories, folder.into());
        let model = number(&mut self.0.models, model.to_owned());
        self.0.rows.push(Row {
            slot_ms: at_ms,
            conversation: chat,
            account,
            directory,
            model,
            speed: Speed::Standard,
            context: Context::Short,
            helper: false,
            reported: false,
            responses: 1,
            tokens: Response {
                output,
                ..Response::default()
            },
            cost: 0,
        });
        self.0.rows.last_mut().unwrap()
    }
}

fn query(by: Breakdown) -> Query {
    Query {
        days: vec![0, DAY, 2 * DAY],
        by,
        account: None,
        outside: true,
    }
}

fn made(query: &Query, record: &Record) -> Report {
    report(
        query,
        &record.0,
        &Known::default(),
        &UsageHistory::default(),
        &Recorded::default(),
    )
}

fn shares(groups: &[Group]) -> Vec<(&str, f64)> {
    groups
        .iter()
        .map(|group| (group.name.as_str(), group.figures.share))
        .collect()
}

fn example() -> Record {
    let mut record = Record::new();
    let chat = record.chat("one", true);
    let other = record.chat("two", false);
    record.used(chat, 0, SHOP, OPUS, 200_000);
    record.used(chat, DAY, CART, OPUS, 100_000).helper = true;
    record.used(other, DAY, SITE, SONNET, 200_000);
    record
}

#[test]
fn use_is_shared_out_by_project_and_worktree() {
    let report = made(&query(Breakdown::Project), &example());
    assert_eq!(shares(&report.groups), [("shop", 0.75), ("site", 0.25)]);
    let shop = &report.groups[0];
    assert_eq!(shop.days, [0.5, 0.25]);
    assert_eq!(shop.directory.as_deref(), Some(Path::new(SHOP)));
    assert_eq!(
        shop.parts
            .iter()
            .map(|part| (part.kind, part.name.as_str(), part.figures.share))
            .collect::<Vec<_>>(),
        [
            (PartKind::Worktree, "", 0.5),
            (PartKind::Worktree, "cart", 0.25),
            (PartKind::Model, OPUS, 0.75),
        ]
    );
    let total = report.total;
    assert_eq!((total.share, total.helpers_share), (1.0, 0.25));
    assert_eq!((total.conversations, total.responses), (2, 3));
    assert_eq!(total.estimated_microusd, Some(8_000_000));
    assert_eq!(total.reported_microusd, None);
}

#[test]
fn use_is_shared_out_by_model_and_project() {
    let report = made(&query(Breakdown::Model), &example());
    assert_eq!(shares(&report.groups), [(OPUS, 0.75), (SONNET, 0.25)]);
    assert_eq!(report.groups[0].provider, Some(Provider::Claude));
    assert_eq!(report.groups[0].parts[0].kind, PartKind::Project);
    assert_eq!(report.groups[0].parts[0].name, "shop");
}

#[test]
fn what_ran_outside_cagents_can_be_left_out() {
    let report = made(
        &Query {
            outside: false,
            ..query(Breakdown::Project)
        },
        &example(),
    );
    assert_eq!(shares(&report.groups), [("shop", 1.0)]);
    assert_eq!(report.conversations.len(), 1);
}

#[test]
fn a_reported_cost_is_never_estimated_as_well() {
    let mut record = Record::new();
    let chat = record.chat("one", true);
    record.used(chat, 0, SHOP, OPUS, 300_000).reported = true;
    record.used(chat, 0, SITE, OPUS, 100_000).reported = true;
    record.used(chat, 0, SITE, OPUS, 50_000);
    record.0.reported.push(Reported {
        conversation: chat,
        account: 0,
        until_ms: 1,
        microusd: 4_000,
    });
    let report = made(&query(Breakdown::Project), &record);
    assert_eq!(report.total.reported_microusd, Some(4_000));
    assert_eq!(report.total.estimated_microusd, Some(1_000_000));
    // It is spread over what the turns used.
    assert_eq!(report.groups[0].figures.reported_microusd, Some(3_000));
    assert_eq!(report.groups[1].figures.reported_microusd, Some(1_000));
}

#[test]
fn a_cost_paid_with_a_key_is_kept_where_its_transcript_counts() {
    let mut record = Record::new();
    let chat = record.chat("one", true);
    record.used(chat, 0, SHOP, OPUS, 300_000).reported = true;
    record.0.accounts.insert(1, "claude:".into());
    record.0.reported.push(Reported {
        conversation: chat,
        account: 1,
        until_ms: 1,
        microusd: 4_000,
    });
    let report = made(&query(Breakdown::Project), &record);
    assert_eq!(report.total.reported_microusd, Some(4_000));
    assert_eq!(report.total.estimated_microusd, None);
}

#[test]
fn a_model_without_a_price_is_named_instead_of_guessed() {
    let mut record = example();
    record.used(0, 0, SHOP, "house-model", 5_000);
    let report = made(&query(Breakdown::Model), &record);
    assert_eq!(report.unpriced, ["house-model"]);
    assert_eq!(report.total.unpriced_tokens, 5_000);
    assert_eq!(report.total.estimated_microusd, Some(8_000_000));
    let last = report.groups.last().unwrap();
    assert_eq!(
        (last.name.as_str(), last.figures.share),
        ("house-model", 0.0)
    );
}

#[test]
fn an_unpriced_model_with_reported_cost_keeps_its_share_and_is_not_unpriced() {
    let mut record = Record::new();
    let priced = record.chat("priced", true);
    let reported = record.chat("reported", true);
    record.used(priced, 0, SHOP, OPUS, 200_000);
    let shop = record.used(reported, 0, SHOP, "house-model", 5_000);
    shop.reported = true;
    shop.responses = 3;
    let site = record.used(reported, 0, SITE, "house-model", 2_000);
    site.reported = true;
    site.responses = 1;
    record.0.reported.push(Reported {
        conversation: reported,
        account: 0,
        until_ms: 1,
        microusd: 4_000_000,
    });
    let report = made(&query(Breakdown::Model), &record);
    assert!(report.unpriced.is_empty(), "{:?}", report.unpriced);
    assert_eq!(report.total.unpriced_tokens, 0);
    assert_eq!(report.total.reported_microusd, Some(4_000_000));
    assert_eq!(report.total.estimated_microusd, Some(4_000_000));
    assert_eq!(shares(&report.groups), [(OPUS, 0.5), ("house-model", 0.5)]);
    let house = &report.groups[1];
    assert_eq!(house.figures.reported_microusd, Some(4_000_000));
    assert_eq!(house.figures.estimated_microusd, None);
    assert_eq!(
        house
            .parts
            .iter()
            .map(|part| (
                part.kind,
                part.name.as_str(),
                part.figures.share,
                part.figures.reported_microusd,
            ))
            .collect::<Vec<_>>(),
        [
            (PartKind::Project, "shop", 0.375, Some(3_000_000)),
            (PartKind::Project, "site", 0.125, Some(1_000_000)),
        ]
    );
    assert_eq!(
        report
            .conversations
            .iter()
            .map(|chat| chat.figures.share)
            .collect::<Vec<_>>(),
        [0.5, 0.5]
    );
}

#[test]
fn an_unpriced_model_with_mixed_reported_and_unreported_turns_counts_only_unreported_tokens() {
    let mut record = Record::new();
    let chat = record.chat("one", true);
    record.used(chat, 0, SHOP, "house-model", 10_000).reported = true;
    record.used(chat, 0, SHOP, "house-model", 5_000);
    record.0.reported.push(Reported {
        conversation: chat,
        account: 0,
        until_ms: 1,
        microusd: 2_000_000,
    });
    let report = made(&query(Breakdown::Model), &record);
    assert_eq!(report.unpriced, ["house-model"]);
    assert_eq!(report.total.unpriced_tokens, 5_000);
    assert_eq!(report.total.reported_microusd, Some(2_000_000));
    assert_eq!(report.total.estimated_microusd, None);
    assert_eq!(shares(&report.groups), [("house-model", 1.0)]);
    assert_eq!(report.groups[0].figures.unpriced_tokens, 5_000);
}

#[test]
fn an_unpriced_model_without_distributed_cost_in_a_mixed_chat_counts_its_unpriced_tokens() {
    let mut record = Record::new();
    let chat = record.chat("one", true);
    record.used(chat, 0, SHOP, OPUS, 100_000).reported = true;
    record.used(chat, 0, SHOP, "house-model", 5_000).reported = true;
    record.0.reported.push(Reported {
        conversation: chat,
        account: 0,
        until_ms: 1,
        microusd: 4_000,
    });
    let report = made(&query(Breakdown::Model), &record);
    assert_eq!(report.unpriced, ["house-model"]);
    assert_eq!(report.total.unpriced_tokens, 5_000);
    assert_eq!(report.total.reported_microusd, Some(4_000));
    assert_eq!(report.total.estimated_microusd, None);
    assert_eq!(shares(&report.groups), [(OPUS, 1.0), ("house-model", 0.0)]);
}

#[test]
fn chats_without_figures_are_counted_as_missing() {
    let began = |sessions: &[(Provider, &str)]| -> HashMap<(Provider, String), i64> {
        sessions
            .iter()
            .map(|(provider, session)| ((*provider, (*session).to_owned()), DAY))
            .collect()
    };
    let known = Known {
        began: began(&[
            (Provider::Claude, "one"),
            (Provider::Claude, "gone"),
            (Provider::Muse, "muse-missing"),
            (Provider::Antigravity, "a"),
            (Provider::Antigravity, "b"),
        ]),
        ..Known::default()
    };
    let missing_on = |record: &Record, account: Option<&str>| -> Vec<_> {
        report(
            &Query {
                account: account.map(str::to_owned),
                ..query(Breakdown::Project)
            },
            &record.0,
            &known,
            &UsageHistory::default(),
            &Recorded::default(),
        )
        .missing
        .into_iter()
        .map(|missing| (missing.provider, missing.reason, missing.conversations))
        .collect()
    };
    let missing = |record: &Record| missing_on(record, None);
    let mut record = example();
    // Only its turns say when a chat a person opened in a pane was at work.
    let opened = 9;
    record.0.conversations.insert(
        opened,
        Conversation {
            provider: Provider::Antigravity,
            session: "opened".into(),
            hosted: true,
            counted: false,
            helpers: 0,
        },
    );
    record.0.ended = HashMap::from([(0, DAY), (opened, DAY)]);
    let mut found = missing(&record);
    found.sort_by_key(|(_, reason, _)| *reason);
    assert_eq!(
        found,
        [
            (Provider::Antigravity, MissingReason::NotKept, 3),
            (Provider::Claude, MissingReason::NoRecord, 1),
            (Provider::Muse, MissingReason::NoRecord, 1),
        ]
    );
    assert_eq!(
        missing_on(&record, Some("claude:/home")),
        [(Provider::Claude, MissingReason::NoRecord, 1)]
    );
    assert_eq!(
        missing_on(&record, Some("muse:/home")),
        [(Provider::Muse, MissingReason::NoRecord, 1)]
    );
    // Its record may be one of those still to be read.
    record.0.progress.left = 1;
    assert_eq!(
        missing(&record),
        [(Provider::Antigravity, MissingReason::NotKept, 3)]
    );
}

#[test]
fn small_groups_are_added_up() {
    let mut record = Record::new();
    let chat = record.chat("one", true);
    for project in 0..GROUPS + 3 {
        record.used(chat, 0, &format!("/none/p{project:03}"), OPUS, 1_000);
    }
    let report = made(&query(Breakdown::Project), &record);
    assert_eq!(report.groups.len(), GROUPS + 1);
    let rest = report.groups.last().unwrap();
    assert_eq!(rest.others, 3);
    assert_eq!(rest.figures.responses, 3);
    assert_eq!(rest.figures.conversations, 1);
}

#[test]
fn an_account_is_chosen_without_hiding_the_others() {
    let mut record = example();
    record.0.accounts.insert(1, "claude:/other".into());
    record.used(0, 0, SITE, OPUS, 300_000).account = 1;
    let known = Known {
        accounts: HashMap::from([("claude:/other".into(), "claude/system".parse().unwrap())]),
        ..Known::default()
    };
    let chosen = |account: &str| {
        report(
            &Query {
                account: Some(account.into()),
                ..query(Breakdown::Project)
            },
            &record.0,
            &known,
            &UsageHistory::default(),
            &Recorded::default(),
        )
    };
    let report = chosen("claude/system");
    assert_eq!(report, chosen("claude:/other"));
    assert_eq!(shares(&report.groups), [("site", 1.0)]);
    let mut accounts: Vec<_> = report
        .accounts
        .iter()
        .map(|account| (account.key.as_str(), account.figures.responses))
        .collect();
    accounts.sort_unstable();
    assert_eq!(accounts, [("claude:/home", 3), ("claude:/other", 1)]);
}

/// A week in which the limit rose by 4% in each of eight hours, while the
/// work here was `output` in them.
fn limited(output: [u64; 8]) -> (Record, UsageHistory) {
    const HOUR: i64 = 3_600_000;
    let mut record = Record::new();
    let chat = record.chat("one", true);
    for (hour, output) in (0..).zip(output) {
        let folder = if hour < 6 { SHOP } else { SITE };
        for quarter in 0..4 {
            let at_ms = hour * HOUR + quarter * SLOT_MS;
            record.used(chat, at_ms, folder, OPUS, output);
        }
    }
    let mut account = AccountHistory::default();
    account.windows.insert(
        "week".into(),
        WindowHistory {
            kind: WindowKind::Weekly,
            label: "Weekly".into(),
            span_secs: Some(7 * 86_400),
            points: (0..=8)
                .map(|hour| Point {
                    from: hour * 3_600,
                    until: hour * 3_600,
                    used: hour as u32 * 400,
                    resets_at: Some(7 * 86_400),
                })
                .collect(),
        },
    );
    let mut history = UsageHistory::default();
    history.accounts.insert("claude:/home".into(), account);
    (record, history)
}

fn week_of((record, history): &(Record, UsageHistory)) -> Week {
    report(
        &query(Breakdown::Project),
        &record.0,
        &Known::default(),
        history,
        &record.0,
    )
    .accounts
    .remove(0)
    .week
    .unwrap()
}

#[test]
fn a_limit_is_split_where_the_work_here_explains_it() {
    let week = week_of(&limited([10_000; 8]));
    assert!((week.used - 0.32).abs() < 1e-6);
    assert_eq!(week.resets_at_ms, Some(7 * DAY));
    let Split::Explained { groups, elsewhere } = week.split else {
        panic!("{:?}", week.split);
    };
    assert_eq!(groups[0].0, "shop");
    assert_eq!(groups[1].0, "site");
    assert!((groups[0].1 - 0.24).abs() < 1e-4, "{groups:?}");
    assert!((groups[1].1 - 0.08).abs() < 1e-4, "{groups:?}");
    assert!(elsewhere.abs() < 1e-4);
}

#[test]
fn a_limit_is_not_split_where_it_fills_up_regardless() {
    let week = week_of(&limited([90_000, 1, 1, 1, 70_000, 1, 1, 1]));
    assert_eq!(week.split, Split::Unexplained);
}

#[test]
fn bot_folders_use_human_bot_names_in_projects_weekly_split_and_untitled_top_chats() {
    const HOUR: i64 = 3_600_000;
    let reviewer_id: uuid::Uuid = "11111111-1111-4111-8111-111111111111".parse().unwrap();
    let bot_dir = cagents::automations::bot_workspace_dir(Path::new("/data"), reviewer_id);
    let bot_dir_str = bot_dir.to_string_lossy().into_owned();

    let mut record = Record::new();
    let bot_chat = record.chat("bot-session-1", true);
    let shop_chat = record.chat("shop-session-1", true);
    for hour in 0..8 {
        let (chat, folder) = if hour < 6 {
            (shop_chat, SHOP)
        } else {
            (bot_chat, bot_dir_str.as_str())
        };
        for quarter in 0..4 {
            let at_ms = hour * HOUR + quarter * SLOT_MS;
            record.used(chat, at_ms, folder, OPUS, 10_000);
        }
    }
    let mut account = AccountHistory::default();
    account.windows.insert(
        "week".into(),
        WindowHistory {
            kind: WindowKind::Weekly,
            label: "Weekly".into(),
            span_secs: Some(7 * 86_400),
            points: (0..=8)
                .map(|hour| Point {
                    from: hour * 3_600,
                    until: hour * 3_600,
                    used: hour as u32 * 400,
                    resets_at: Some(7 * 86_400),
                })
                .collect(),
        },
    );
    let mut history = UsageHistory::default();
    history.accounts.insert("claude:/home".into(), account);

    let known = Known {
        bots: HashMap::from([(reviewer_id, "Permission reviewer".into())]),
        ..Known::default()
    };
    let by_project = report(
        &query(Breakdown::Project),
        &record.0,
        &known,
        &history,
        &record.0,
    );

    assert_eq!(
        shares(&by_project.groups),
        [("shop", 0.75), ("Permission reviewer", 0.25)]
    );
    let bot_convo = by_project
        .conversations
        .iter()
        .find(|chat| chat.session == "bot-session-1")
        .unwrap();
    assert_eq!(bot_convo.project, "Permission reviewer");
    assert_eq!(bot_convo.title.as_deref(), Some("Permission reviewer"));

    let Split::Explained { groups, .. } = &by_project.accounts[0].week.as_ref().unwrap().split
    else {
        panic!("expected explained split");
    };
    assert_eq!(groups[0].0, "shop");
    assert_eq!(groups[1].0, "Permission reviewer");

    // Under Breakdown::Model, project parts also show the bot name.
    let by_model = report(
        &query(Breakdown::Model),
        &record.0,
        &known,
        &history,
        &record.0,
    );
    let project_parts: Vec<&str> = by_model.groups[0]
        .parts
        .iter()
        .filter(|part| part.kind == PartKind::Project)
        .map(|part| part.name.as_str())
        .collect();
    assert_eq!(project_parts, ["shop", "Permission reviewer"]);
}

#[test]
fn bots_with_colliding_names_are_disambiguated_by_short_id() {
    let first: uuid::Uuid = "11111111-1111-4111-8111-111111111111".parse().unwrap();
    let second: uuid::Uuid = "22222222-2222-4222-8222-222222222222".parse().unwrap();
    let dir_a = cagents::automations::bot_workspace_dir(Path::new("/data"), first);
    let dir_b = cagents::automations::bot_workspace_dir(Path::new("/data"), second);

    let mut record = Record::new();
    let chat_a = record.chat("a", true);
    let chat_b = record.chat("b", true);
    record.used(chat_a, 0, &dir_a.to_string_lossy(), OPUS, 200_000);
    record.used(chat_b, 0, &dir_b.to_string_lossy(), OPUS, 100_000);

    let known = Known {
        bots: HashMap::from([
            (first, "Nightly triage".into()),
            (second, "Nightly triage".into()),
        ]),
        ..Known::default()
    };
    let report = report(
        &query(Breakdown::Project),
        &record.0,
        &known,
        &UsageHistory::default(),
        &Recorded::default(),
    );
    assert_eq!(
        report
            .groups
            .iter()
            .map(|group| group.name.as_str())
            .collect::<Vec<_>>(),
        ["Nightly triage (11111111)", "Nightly triage (22222222)"]
    );
}
