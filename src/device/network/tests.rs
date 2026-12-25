use super::*;
use serde_json::{Value, json};
use std::{
    io::Read,
    os::unix::net::UnixListener,
    thread::{self, JoinHandle},
};

/// A service that gives one connection after another its answer, or closes it
/// where there is none, and then ends. It returns what it was asked.
fn service(answers: Vec<Option<Value>>) -> (tempfile::TempDir, Daemon, JoinHandle<Vec<String>>) {
    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("service.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let serves = thread::spawn(move || {
        let answer = |answer: Option<Value>| {
            let (mut stream, _) = listener.accept().unwrap();
            let mut length = [0; 4];
            stream.read_exact(&mut length).unwrap();
            let mut question = vec![0; u32::from_be_bytes(length) as usize];
            stream.read_exact(&mut question).unwrap();
            if let Some(answer) = answer {
                any_version::write_any_version(&mut stream, &answer).unwrap();
            }
            let question: Value = serde_json::from_slice(&question).unwrap();
            question["ask"].as_str().unwrap().to_owned()
        };
        answers.into_iter().map(answer).collect()
    });
    let daemon = Daemon {
        socket: Some(socket),
    };
    (folder, daemon, serves)
}

#[test]
fn what_the_service_says_is_passed_on() {
    let hello = json!({"hello": {"version": "0.2.20", "tree": "/versions/a", "serving": true}});
    let status = json!({"status": {
        "trouble": "It is still restoring",
        "preparing": {"state": "failed", "version": "0.2.21", "received": 5, "size": 9, "why": "No room"},
    }});
    let (_folder, daemon, serves) = service(vec![Some(hello), Some(status)]);
    let expected = Running {
        version: "0.2.20".into(),
        serving: true,
        tree: Some("/versions/a".into()),
        preparing: Some(Preparing {
            state: "failed".into(),
            version: Some("0.2.21".into()),
            received: 5,
            size: 9,
            why: Some("No room".into()),
        }),
        trouble: Some("It is still restoring".into()),
    };
    assert_eq!(daemon.running(), Some(expected));
    assert_eq!(serves.join().unwrap(), ["hello", "status"]);
    // It has ended, and its socket is still there.
    assert_eq!(daemon.running(), None);
    assert!(daemon.look().unwrap_err().retry);
    assert_eq!(Daemon { socket: None }.running(), None);
}

#[test]
fn one_that_lets_another_take_over_is_asked_again() {
    let hello = json!({"hello": {"version": "0.2.21", "serving": true}});
    let (_folder, daemon, serves) = service(vec![None, Some(hello), None, None]);
    let running = daemon.running().unwrap();
    assert_eq!((&*running.version, running.serving), ("0.2.21", true));
    assert_eq!(
        serves.join().unwrap(),
        ["hello", "hello", "status", "status"]
    );

    // One with as many clients as it can serve says so in its own protocol.
    let busy = || Some(json!(["busy"]));
    let hello = json!({"hello": {"version": "0.2.21"}});
    let status = json!({"status": {"trouble": "It is busy"}});
    let (_folder, daemon, serves) = service(vec![busy(), Some(hello), busy(), Some(status)]);
    let running = daemon.running().unwrap();
    assert_eq!(running.version, "0.2.21");
    assert_eq!(running.trouble.as_deref(), Some("It is busy"));
    serves.join().unwrap();

    // As one from before all this does, however often it is asked.
    let (_folder, daemon, serves) = service(vec![None, None]);
    let running = daemon.running().unwrap();
    assert_eq!((&*running.version, running.serving), ("unknown", false));
    serves.join().unwrap();
}

#[test]
fn a_refusal_keeps_its_meaning() {
    let refused = |reason: &str| {
        let why = format!("because of {reason}");
        json!({"refused": {"why": why, "retry": false, "reason": reason}})
    };
    let (_folder, daemon, serves) = service(vec![
        Some(json!({"prepare": {"accepted": true}})),
        Some(refused("installer")),
        Some(refused("caller")),
        Some(refused("mood")),
        Some(json!({"unsupported": "prepare"})),
    ]);
    daemon.look().unwrap();
    for (word, reason) in [
        ("installer", Some(Refused::CANT)),
        ("caller", Some(Refused::CALLER)),
        ("mood", None),
    ] {
        let refused = daemon.look().unwrap_err();
        assert_eq!(refused.reason.as_deref(), reason);
        assert_eq!(refused.why, format!("because of {word}"));
        assert!(!refused.retry);
    }
    assert!(daemon.look().unwrap_err().retry);
    assert_eq!(serves.join().unwrap(), ["prepare"; 5]);
}
