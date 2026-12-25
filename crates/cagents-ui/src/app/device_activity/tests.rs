use super::*;
use crate::{
    agent::Provider,
    agent_execution::{
        Lineage,
        directory::{Entry, Relation, Surface},
    },
    notifications::{Event, Evidence, Notice},
};

fn member(id: TerminalId, channel: Option<ChannelId>, state: ActivityState) -> Member {
    Member {
        session: Entry {
            id,
            surface: Surface::Chat,
            provider: Some(Provider::Claude),
            title: None,
            channel,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            delegation: None,
            relation: Relation::Peer,
            lineage: Lineage(id),
        },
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

fn notice(session: TerminalId, kind: Kind, acknowledged: bool) -> Notice {
    Notice {
        id: uuid::Uuid::new_v4(),
        event: Event::session(
            session,
            Provider::Claude,
            "/repo".into(),
            Evidence {
                key: format!("{kind:?}"),
                kind,
            },
        ),
        delivered: true,
        acknowledged,
        window: None,
    }
}

/// A channel shows its agents together: what works, and news nobody read,
/// at its worst. Read news, an exited agent's last state and a session in
/// no channel show nothing.
#[test]
fn a_channel_shows_its_agents_together() {
    let channel = ChannelId::new();
    let [works, failed, left, loose] = [(); 4].map(|()| TerminalId::new());
    let mut exited = member(left, Some(channel), ActivityState::Question);
    exited.exited = true;
    let mut activity = Activity::default();
    activity.hear(Told::Sessions(sessions(vec![
        member(works, Some(channel), ActivityState::Working),
        member(failed, Some(channel), ActivityState::Idle),
        exited,
        member(loose, None, ActivityState::Question),
    ])));
    activity.hear(Told::Unread(unread(&Snapshot {
        notices: vec![
            notice(works, Kind::Succeeded, true),
            notice(failed, Kind::Failed, false),
            notice(failed, Kind::Succeeded, false),
        ],
        diagnostic: None,
    })));

    let channels = activity.channels();
    assert_eq!(channels.keys().copied().collect::<Vec<_>>(), [channel]);
    let shown = channels[&channel];
    let mut expected = AttentionSummary::card(Some(ActivityState::Working), false, None);
    expected.add(AttentionSummary::card(
        Some(ActivityState::Idle),
        true,
        Some(UpdateConcern::Failed),
    ));
    expected.add(AttentionSummary::card(
        Some(ActivityState::Idle),
        false,
        None,
    ));
    assert!(shown.open);
    assert_eq!(shown.attention, expected);
    assert!(!shown.attention.waits_on_user());
}

/// A device that stops answering is lost until it says something again; its
/// channels stay known to have been open.
#[test]
fn a_lost_device_is_back_once_it_tells_something() {
    let channel = ChannelId::new();
    let told = Told::Sessions(sessions(vec![member(
        TerminalId::new(),
        Some(channel),
        ActivityState::Working,
    )]));
    let mut activity = Activity::default();
    activity.hear(told.clone());
    activity.hear(Told::Lost(Topic::Sessions, Loss::Silent));
    assert!(activity.lost() == Some(Loss::Silent) && activity.channels()[&channel].open);
    // News from the other connection doesn't bring this one back.
    activity.hear(Told::Unread(Unread::new()));
    assert!(activity.lost().is_some());
    activity.hear(told);
    assert_eq!(activity.lost(), None);
}

/// A window that stops watching closes the connection a watch waits on, and
/// keeps none opened after.
#[test]
fn a_stopped_watch_closes_its_connection() {
    use std::io::Read;

    let (held, mut far) = UnixStream::pair().unwrap();
    let watching = Watching::default();
    let socket = watching.0[0].clone();
    socket.hold(&held).unwrap();
    // A watch that ended closes its connection too, and may open another.
    let (ended, mut other) = UnixStream::pair().unwrap();
    let next = watching.0[1].clone();
    next.hold(&ended).unwrap();
    next.release();
    assert_eq!(other.read(&mut [0]).unwrap(), 0);
    assert!(next.hold(&ended).is_ok());
    drop(watching);
    assert_eq!(far.read(&mut [0]).unwrap(), 0);
    assert!(socket.hold(&held).is_err());
}

/// A device that can't be reached is asked again only after a wait, and not
/// at all once nobody listens.
#[test]
fn an_unreachable_device_is_not_asked_over_and_over() {
    let (told, heard) = async_channel::unbounded();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = attempts.clone();
    let watcher = std::thread::spawn(move || {
        watch(Topic::Sessions, &told, &Socket::default(), || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ControlError::Connect(
                std::io::ErrorKind::ConnectionRefused.into(),
            ))
        });
    });
    assert_eq!(
        heard.recv_blocking().unwrap(),
        Told::Lost(Topic::Sessions, Loss::Silent)
    );
    drop(heard);
    watcher.join().unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A daemon of a version this window can't talk to says so, rather than
/// looking idle or switched off.
#[test]
fn an_incompatible_device_is_told_from_a_silent_one() {
    let (told, heard) = async_channel::unbounded();
    let watcher = std::thread::spawn(move || {
        watch(Topic::Notices, &told, &Socket::default(), || {
            Err(ControlError::UnsupportedVersion { actual: 1 })
        });
    });
    let answer = heard.recv_blocking().unwrap();
    drop(heard);
    watcher.join().unwrap();
    assert_eq!(answer, Told::Lost(Topic::Notices, Loss::Incompatible));
}

/// Silence and a broken connection are a lost device; a refusal or an older
/// daemon is one that only doesn't tell this.
#[test]
fn a_silent_device_is_lost_and_a_refusing_one_is_not() {
    use crate::terminal_ipc::{FrameError, ProtocolErrorCode};

    let remote = |retryable| ControlError::Remote {
        code: ProtocolErrorCode::InvalidRequest,
        message: "no".into(),
        retryable,
    };
    assert!(doesnt_tell(&remote(false)));
    assert!(!doesnt_tell(&remote(true)));
    assert!(!doesnt_tell(&ControlError::ConnectionClosed));
    assert!(!doesnt_tell(&ControlError::ReplyTimeout {
        timeout: Duration::from_secs(1),
        error: FrameError::Io(std::io::ErrorKind::TimedOut.into()),
    }));
}
