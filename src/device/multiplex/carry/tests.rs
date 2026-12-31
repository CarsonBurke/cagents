use super::super::tests::Attended;
use super::*;
use std::{
    os::{fd::IntoRawFd, unix::fs::symlink},
    sync::atomic::{AtomicUsize, Ordering},
};

/// The session as the next program has it: written down, and read again from
/// the same descriptors.
fn handed_on(session: Bridged) -> Bridged {
    let file = session.write_down(None).unwrap();
    let Bridged {
        input,
        output,
        relays,
        ..
    } = session;
    for relay in relays.into_values() {
        // Stays open under its number, as it does over `exec`.
        let _ = relay.socket.into_raw_fd();
    }
    // SAFETY: the relays gave their descriptors up.
    unsafe { Bridged::read_back(file, input, output) }
        .unwrap()
        .0
}

/// A device that hands its session on at every `nth` ping.
fn restless(nth: usize) -> (Attended, Arc<AtomicUsize>) {
    let handovers = Arc::new(AtomicUsize::new(0));
    let counted = handovers.clone();
    let window = Attended::served(move |mut session, open, _| {
        let mut pings = 0;
        let mut replaced = || {
            pings += 1;
            pings % nth == 0
        };
        while let Some(left) = serve(session, open.clone(), &mut replaced)? {
            counted.fetch_add(1, Ordering::SeqCst);
            session = handed_on(left);
        }
        Ok(())
    });
    (window, handovers)
}

/// A window that uploads on one stream and reads what comes back.
struct Upload {
    window: Attended,
    /// What the device still takes, and what it is owed for bytes read here.
    credit: usize,
    owed: u32,
    received: Vec<u8>,
}

impl Upload {
    fn take(&mut self) -> Kind {
        let frame = self.window.frame().expect("the session goes on");
        match frame.kind {
            Kind::Data => {
                self.owed += frame.payload.len() as u32;
                self.received.extend(&frame.payload);
            }
            Kind::Credit => {
                let granted = u32::from_be_bytes(frame.payload[..].try_into().unwrap());
                self.credit += granted as usize;
            }
            _ => {}
        }
        frame.kind
    }

    /// Between two frames, unlike what [`Self::take`] is called in.
    fn give_credit(&mut self) {
        let owed = std::mem::take(&mut self.owed);
        if owed > 0 {
            self.window.say(Kind::Credit, 1, &owed.to_be_bytes());
        }
    }
}

#[test]
fn no_byte_is_lost_or_repeated_over_many_handovers() {
    assert!(!hand_on_while_uploading(1, &[0; 8]));
}

/// Each version packs from the first ping to its handover at the second, and
/// what waits then is packed by the one that stops.
#[test]
fn no_byte_is_lost_or_repeated_between_versions_that_pack() {
    assert!(hand_on_while_uploading(2, &packed::ping(0)));
}

/// More than a stream's credit goes through in both directions, and each
/// handover comes in the middle of a frame. Returns whether any of it arrived
/// packed.
fn hand_on_while_uploading(nth: usize, ping: &[u8]) -> bool {
    const ROUNDS: usize = 40;
    const CHUNK: usize = 20_000;
    const { assert!(ROUNDS * CHUNK > 2 * WINDOW) };
    let framed = |kind, payload: &[u8]| {
        let mut outbound = Outbound::default();
        outbound.push(kind, 1, payload);
        Vec::from(outbound.bytes)
    };
    let (mut window, handovers) = restless(nth);
    let daemon = window.open(1);
    let echo = thread::spawn(move || {
        io::copy(&mut &daemon, &mut &daemon).unwrap();
        daemon.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let mut upload = Upload {
        window,
        credit: WINDOW,
        owed: 0,
        received: Vec::new(),
    };

    let sent = (0..ROUNDS * CHUNK)
        .map(|index| (index / 7) as u8)
        .collect::<Vec<_>>();
    // What is left to send of a frame that was begun.
    let mut rest = Vec::new();
    for chunk in sent.chunks(CHUNK) {
        while upload.credit < CHUNK {
            upload.take();
        }
        upload.credit -= CHUNK;
        upload.window.window.write_all(&rest).unwrap();
        upload.give_credit();
        upload.window.say(Kind::Ping, 0, ping);
        let mut frame = framed(Kind::Data, chunk);
        rest = frame.split_off(CHUNK / 2);
        upload.window.window.write_all(&frame).unwrap();
        while upload.take() != Kind::Pong {}
    }
    upload.window.window.write_all(&rest).unwrap();
    upload.window.say(Kind::Eof, 1, &[]);
    loop {
        upload.give_credit();
        if upload.take() == Kind::Eof {
            break;
        }
    }
    echo.join().unwrap();
    let received = upload.received;
    assert!(received == sent, "{} of {}", received.len(), sent.len());
    assert_eq!(handovers.load(Ordering::SeqCst), ROUNDS / nth);
    let Attended {
        window,
        decoder,
        session,
        ..
    } = upload.window;
    window.shutdown(std::net::Shutdown::Write).unwrap();
    session.join().unwrap().unwrap();
    decoder.has_unpacked()
}

/// Which half of a stream has ended goes along.
#[test]
fn a_half_closed_stream_goes_on_with_its_other_half() {
    let (mut window, handovers) = restless(1);
    let mut asked = window.open(1);
    let mut told = window.open(2);
    window.say(Kind::Eof, 1, &[]);
    told.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(window.hears(Kind::Eof));
    window.ping();
    window.ping();

    assert_eq!(asked.read_to_end(&mut Vec::new()).unwrap(), 0);
    asked.write_all(b"late answer").unwrap();
    let answer = window.frame().unwrap();
    assert_eq!((answer.kind, answer.stream), (Kind::Data, 1));
    assert_eq!(answer.payload, b"late answer");
    window.say(Kind::Data, 2, b"late word");
    let mut word = [0; 9];
    told.read_exact(&mut word).unwrap();
    assert_eq!(&word, b"late word");
    assert_eq!(handovers.load(Ordering::SeqCst), 2);
}

/// A service that is replaced closes its connection right after its last
/// words. The stream ends once the window has taken them, though another
/// version serves it by then.
#[test]
fn a_stream_whose_service_left_ends_once_its_last_words_are_taken() {
    let (mut window, handovers) = restless(1);
    let mut service = window.open(1);
    service.write_all(b"last words").unwrap();
    drop(service);
    assert!(window.hears(Kind::Eof));
    for _ in 0..2 {
        window.say(Kind::Ping, 0, &[0; 8]);
        assert_eq!(window.frame().unwrap().kind, Kind::Pong);
    }
    window.say(Kind::Credit, 1, &10_u32.to_be_bytes());
    let end = window.frame().unwrap();
    assert_eq!((end.kind, end.stream), (Kind::Close, 1));
    assert_eq!(handovers.load(Ordering::SeqCst), 2);
}

#[test]
fn a_note_that_describes_no_session_is_refused() {
    let read = |bytes: &[u8]| {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let null = || File::options().read(true).write(true).open("/dev/null");
        // SAFETY: none of these names a descriptor that is taken over.
        unsafe { Bridged::read_back(file, null().unwrap(), null().unwrap()) }
    };
    let note = |json: &str| [&(json.len() as u32).to_be_bytes()[..], json.as_bytes()].concat();
    // What a later version adds is passed over; what this one misses has a
    // default.
    assert!(
        read(&note(r#"{"greeted":true,"later":[1]}"#))
            .unwrap()
            .0
            .greeted
    );
    for refused in [
        Vec::new(),
        vec![255; 8],
        note("not a session"),
        note(r#"{"arrived":5}"#),
        note(r#"{"leaving":99999999999}"#),
        note(
            r#"{"streams":[{"id":1,"descriptor":1,"arrived":0,"credit":0,"consumed":0,"read_done":false,"peer_done":false,"write_done":false}]}"#,
        ),
    ] {
        assert!(read(&refused).is_err(), "{refused:?}");
    }
}

/// A session that has much to send sends it first, so that what goes along
/// stays within what the other version takes.
#[test]
fn a_session_is_handed_on_once_it_has_little_left_to_send() {
    let (left, handed_on) = mpsc::channel();
    let mut window = Attended::served(move |mut session, open, _| {
        while session.outbound.bytes.len() < 2 * OUTBOUND_LIMIT {
            session.outbound.push(Kind::Data, 9, &[0; MAX_PAYLOAD]);
        }
        let session = serve(session, open, || true)?.expect("a session to hand on");
        left.send(session.outbound.bytes.len()).unwrap();
        Ok(())
    });
    window.say(Kind::Ping, 0, &[0; 8]);
    while window.frame().is_some() {}
    assert!(handed_on.recv().unwrap() < OUTBOUND_LIMIT);

    let null = || File::options().read(true).write(true).open("/dev/null");
    let mut session = Bridged::new(null().unwrap(), null().unwrap());
    session.outbound.bytes.extend(vec![0; NOTE_LIMIT + 1]);
    assert!(session.write_down(None).is_err());
}

/// A program at the end of a link, as an update repoints it.
struct Updated {
    directory: tempfile::TempDir,
    successor: Successor,
}

impl Updated {
    /// One whose later version runs `script` with the session's descriptor.
    fn whose_later_version(script: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("cagents");
        symlink(directory.path(), &link).unwrap();
        Self::at(link, directory, script)
    }

    fn at(link: PathBuf, directory: tempfile::TempDir, script: &str) -> Self {
        let installed = Arc::new(Installed::new(link.clone(), identity(&link).ok()));
        Self {
            directory,
            successor: Successor::new(installed, vec!["-c".into(), script.into()]),
        }
    }

    fn update_to(&self, program: &str) {
        let link = self.directory.path().join("next");
        symlink(program, &link).unwrap();
        fs::rename(link, self.directory.path().join("cagents")).unwrap();
    }

    /// The answer once the later version was tried.
    fn answer(&mut self) -> bool {
        assert!(!self.successor.ready(), "answered without having tried it");
        assert!(self.successor.rehearsal.is_some(), "tried nothing");
        let deadline = Instant::now() + REHEARSAL;
        while self.successor.rehearsal.is_some() {
            assert!(Instant::now() < deadline);
            if self.successor.ready() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }
}

#[test]
fn only_a_program_that_can_go_on_with_a_session_is_handed_one() {
    let mut able = Updated::whose_later_version(
        r#"test "$0 $1" = "--carry 2" && test "$(tail -c +5 <&2 | head -c 1)" = "{""#,
    );
    assert!(!able.successor.ready());
    assert!(
        able.successor.rehearsal.is_none(),
        "tried what runs already"
    );
    able.update_to("/bin/sh");
    assert!(able.answer());
    // Another one came while a stream was being opened, and wasn't tried.
    able.update_to("/bin/cat");
    let null = || File::options().read(true).write(true).open("/dev/null");
    let session = Bridged::new(null().unwrap(), null().unwrap());
    able.successor.become_with(&session);

    // As 0.2.19 answers an argument it doesn't know. It is asked again, but
    // not at once.
    let mut unable = Updated::whose_later_version("exit 2");
    unable.update_to("/bin/sh");
    for _ in 0..2 {
        assert!(!unable.answer());
        assert!(!unable.successor.ready());
        assert!(unable.successor.rehearsal.is_none());
        assert!(unable.successor.again > Instant::now());
        unable.successor.again = Instant::now();
    }
    assert_eq!(unable.successor.pause, RETRY * 4);

    // Between two versions there may be none, also when a session begins.
    let directory = tempfile::tempdir().unwrap();
    let link = directory.path().join("cagents");
    let mut missing = Updated::at(link, directory, "exit 0");
    assert!(!missing.successor.ready());
    missing.update_to("/bin/sh");
    assert!(missing.answer());
}

#[test]
fn an_update_before_the_first_look_is_tried_only_once_even_for_a_launcher() {
    let directory = tempfile::tempdir().unwrap();
    let link = directory.path().join("cagents");
    symlink("/bin/sh", &link).unwrap();
    let installed = Installed::new(link.clone(), None);
    let tried = installed.other().expect("already replaced before startup");
    assert_eq!(tried, identity(&link).unwrap());

    let null = || {
        File::options()
            .read(true)
            .write(true)
            .open("/dev/null")
            .unwrap()
    };
    let file = Bridged::new(null(), null())
        .write_down(Some(tried))
        .unwrap();
    // SAFETY: the session holds no stream descriptors.
    let (_, carried) = unsafe { Bridged::read_back(file, null(), null()) }.unwrap();
    assert_eq!(Installed::new(link.clone(), carried).other(), None);

    // Even an update while the launcher was starting is noticed.
    fs::remove_file(&link).unwrap();
    symlink("/bin/cat", &link).unwrap();
    assert_eq!(
        Installed::new(link.clone(), carried).other(),
        Some(identity(&link).unwrap())
    );
}
