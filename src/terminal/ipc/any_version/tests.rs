use std::{
    ffi::OsString,
    io::{Read, Write},
    os::unix::{ffi::OsStringExt, net::UnixStream},
    thread,
    time::{Duration, Instant},
};

use super::*;

/// Everything a release has written, which every later one still reads. Only
/// ever add to these: the text of what an earlier release wrote doesn't change.
const ASKS: &[&str] = &[
    // 0.2.20
    r#"{"ask":"hello"}"#,
    r#"{"ask":"status"}"#,
    r#"{"ask":"work"}"#,
    r#"{"ask":"stop"}"#,
    r#"{"ask":"stop","anyway":true}"#,
    r#"{"ask":"update","to":"/home/a/.local/share/cagents/versions/0.2.21"}"#,
    r#"{"ask":"prepare"}"#,
    r#"{"ask":"prepare","version":"0.2.21"}"#,
    r#"{"ask":"window_failed","to":"/opt/cagents/versions/0.2.21-0123abcd","why":"its window crashed"}"#,
];
const ANSWERS: &[&str] = &[
    // 0.2.20
    r#"{"hello":{"version":"0.2.20","protocol":331,"oldest_protocol":331,"tree":"/versions/0.2.20","pid":7,"turn":3,"serving":true,"asks":["hello","status","work","stop"]}}"#,
    r#"{"status":{"serving":false,"stopping":false,"returning":2,"trouble":"No room on the disk","chats":3,"terminals":2,"working":1,"waiting":1,"left_running":1}}"#,
    r#"{"status":{"serving":true,"stopping":false,"returning":0,"chats":0,"terminals":0,"working":0,"waiting":0,"left_running":0,"next":{"version":"0.2.21","tree":"/versions/0.2.21-1f0c"},"preparing":{"state":"fetching","version":"0.2.22","received":7,"size":9}}}"#,
    r#"{"status":{"serving":true,"stopping":false,"returning":0,"chats":0,"terminals":0,"working":0,"waiting":0,"left_running":0,"preparing":{"state":"failed","version":"0.2.21","why":"It needs 3 MB more space"}}}"#,
    r#"{"status":{"serving":true,"stopping":false,"returning":0,"updating":"/versions/0.2.22-9ab3","update_failed":{"to":"/versions/0.2.21-1f0c","why":"it wasn't ready in time"},"chats":0,"terminals":0,"working":0,"waiting":0,"left_running":0}}"#,
    r#"{"work":{"sessions":[{"id":"0b","kind":"chat","name":"Fix login","state":"working","agent":"Claude","directory":"/repo"},{"id":"0c","kind":"terminal"}],"more":4}}"#,
    r#"{"work":{"sessions":[]}}"#,
    r#"{"stop":{"accepted":true}}"#,
    r#"{"update":{"accepted":true}}"#,
    r#"{"prepare":{"accepted":true}}"#,
    r#"{"window_failed":{"accepted":false}}"#,
    r#"{"refused":{"why":"Stopping would end 1 terminal","retry":false,"reason":"work"}}"#,
    r#"{"refused":{"why":"Too many changes are waiting","retry":true}}"#,
    r#"{"unsupported":"dance"}"#,
];

#[test]
fn what_a_release_wrote_is_read_and_written_alike() {
    for text in ASKS {
        let ask: Ask = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&ask).unwrap(), *text);
        assert!(is_any_version(text.as_bytes()));
    }
    for text in ANSWERS {
        let answer: Answer = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&answer).unwrap(), *text);
        assert!(is_any_version(text.as_bytes()));
    }
}

#[test]
fn a_path_that_isnt_unicode_costs_an_answer_only_itself() {
    let path = Some(PathBuf::from(OsString::from_vec(vec![b'/', 0xff])));
    let answer = Answer {
        status: Some(Status {
            updating: path.clone(),
            update_failed: Some(UpdateFailed {
                to: path.clone(),
                why: "it wasn't ready in time".into(),
            }),
            next: Some(Next {
                version: "0.2.21".into(),
                tree: path,
            }),
            ..Status::default()
        }),
        ..Answer::default()
    };
    let read: Answer = serde_json::from_slice(&serde_json::to_vec(&answer).unwrap()).unwrap();
    let status = read.status.unwrap();
    assert_eq!(status.updating, None);
    assert_eq!(status.update_failed.unwrap().to, None);
    assert_eq!(status.next.unwrap().version, "0.2.21");
}

#[test]
fn a_later_release_may_say_more_or_less() {
    // It stops at once, which is why a stop with a condition can't be this one.
    let ask: Ask = serde_json::from_str(r#"{"ask":"stop","when":"tonight"}"#).unwrap();
    assert_eq!(ask, Ask::new(STOP));
    let answer: Answer =
        serde_json::from_str(r#"{"hello":{"version":"3.0","moon":{"phase":[1,2]}},"mood":"fine"}"#)
            .unwrap();
    assert_eq!(
        answer.hello.unwrap(),
        Hello {
            version: "3.0".into(),
            ..Hello::default()
        }
    );
}

/// Asks `hello` of somebody who does `service` with the connection.
fn asked(service: impl FnOnce(UnixStream) + Send + 'static) -> Result<Answer, AskError> {
    let (mut stream, peer) = UnixStream::pair().unwrap();
    let service = thread::spawn(move || service(peer));
    let answer = ask_on(
        &mut stream,
        &Ask::new(HELLO),
        Instant::now() + Duration::from_secs(5),
    );
    drop(stream);
    service.join().unwrap();
    answer
}

fn read_question(peer: &mut UnixStream) {
    let payload = read_frame_decoding(peer, MAX_FRAME_BYTES, |payload| Ok(payload.to_vec()));
    assert_eq!(payload.unwrap().unwrap(), br#"{"ask":"hello"}"#);
}

#[test]
fn who_asks_learns_why_there_is_no_answer() {
    let answered = asked(|mut peer| {
        read_question(&mut peer);
        write_any_version(
            &mut peer,
            &Answer {
                hello: Some(Hello::default()),
                ..Answer::default()
            },
        )
        .unwrap();
    });
    assert_eq!(answered.unwrap().hello, Some(Hello::default()));

    // As a release from before the contract does.
    assert!(matches!(
        asked(|mut peer| read_question(&mut peer)),
        Err(AskError::Closed)
    ));
    // One that has too many clients refuses without reading.
    assert!(matches!(
        asked(|mut peer| {
            super::super::write_frame(&mut peer, &(PROTOCOL_VERSION, "too many")).unwrap();
        }),
        Err(AskError::Busy)
    ));
    assert!(matches!(
        asked(|mut peer| {
            read_question(&mut peer);
            peer.write_all(&[0, 0, 0, 9, b'{']).unwrap();
        }),
        Err(AskError::Closed)
    ));
}

#[cfg(feature = "host")]
#[test]
fn a_question_that_cant_be_read_is_told_from_the_ordinary_protocol() {
    let first = |payload: &[u8]| {
        let mut frame = Vec::new();
        write_payload(&mut frame, payload).unwrap();
        match read_first(&mut frame.as_slice(), MAX_FRAME_BYTES, |_| Ok(())) {
            Ok(Some(First::Ask(ask))) => ask.map_err(|refused| refused.reason),
            _ => panic!("a question was taken for the ordinary protocol"),
        }
    };
    assert_eq!(first(br#"{"ask":"hello"}"#), Ok(Ask::new(HELLO)));
    let unreadable = Err(Some(Refused::UNREADABLE.to_owned()));
    assert_eq!(first(br#"{"ask":"stop","anyway":null}"#), unreadable);
    let long = format!(r#"{{"ask":"{}"}}"#, "a".repeat(MAX_ASK_BYTES));
    assert_eq!(first(long.as_bytes()), unreadable);
    // Nor does a later one end the connection without a word.
    let mut frame = Vec::new();
    write_payload(&mut frame, long.as_bytes()).unwrap();
    let later = read_ask(&mut frame.as_slice()).unwrap().unwrap();
    assert_eq!(later.map_err(|refused| refused.reason), unreadable);
}

#[test]
fn an_answer_that_never_comes_ends_at_the_deadline() {
    let (mut stream, mut peer) = UnixStream::pair().unwrap();
    let error = ask_on(
        &mut stream,
        &Ask::new(HELLO),
        Instant::now() + Duration::from_millis(50),
    )
    .unwrap_err();
    assert!(matches!(error, AskError::Interrupted(_)), "{error}");
    let mut asked = [0; 4 + 15];
    peer.read_exact(&mut asked).unwrap();
}
