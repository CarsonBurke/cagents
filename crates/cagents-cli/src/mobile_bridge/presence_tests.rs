use std::{os::unix::net::UnixStream, sync::mpsc, thread};

use cagents::{
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal::ipc::{
        ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ServerEnvelope,
        ServerMessage, ServerResponse,
        capabilities::Capabilities,
        named::{Frame, NamedEnvelope, Operation, PhoneWatching, PhoneWatchingReply},
        read_frame, write_frame,
    },
};

use super::*;

/// A daemon offering `offer`, which answers each report and passes it on.
fn daemon(
    offer: Capabilities,
) -> (
    ControlClient,
    mpsc::Receiver<PhoneWatching>,
    thread::JoinHandle<()>,
) {
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("fixture-session"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-daemon"),
    };
    let (stream, mut wire) = UnixStream::pair().unwrap();
    let (reports, received) = mpsc::channel();
    let served = thread::spawn(move || {
        wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello = read_frame::<ClientEnvelope>(&mut wire).unwrap().unwrap();
        let welcome = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.request_id),
            proof: proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            },
        };
        write_frame(&mut wire, &offer.with_frame(welcome)).unwrap();
        // Until the bridge's connection closes.
        while let Some(frame) = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut wire, Frame::<ClientEnvelope>::decode)
            .unwrap()
        {
            let Frame::Named(request) = frame else {
                panic!("only reports are sent");
            };
            assert_eq!(request.capability(), Some(PhoneWatching::CAPABILITY));
            reports
                .send(request.decode_payload::<PhoneWatching>().unwrap())
                .unwrap();
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                proof.clone(),
                PhoneWatching::CAPABILITY,
                PhoneWatchingReply,
            )
            .unwrap();
            write_frame(&mut wire, &reply.wire()).unwrap();
        }
    });
    (
        ControlClient::from_stream(stream).unwrap(),
        received,
        served,
    )
}

fn report(phone: &str, watching: bool) -> PhoneWatching {
    PhoneWatching {
        phone: phone.into(),
        watching,
    }
}

#[test]
fn the_daemon_hears_when_the_proven_phone_watches_and_while_it_keeps_talking() {
    let (mut control, reports, served) = daemon(Capabilities::supported());
    let mut presence = Presence::default();
    let start = Instant::now();

    // Nothing is said for a phone that hasn't proved its key.
    presence.report(&mut control, true, start);
    // Proved, but not watching: the daemon assumes as much already.
    presence.identified("SHA256:phone");
    presence.report(&mut control, false, start);
    // It opens the watch.
    presence.report(&mut control, true, start);
    // Lines soon after say nothing new.
    presence.report(&mut control, true, start + RENEW - Duration::from_secs(1));
    // Later ones renew the watch before its lease runs out.
    presence.report(&mut control, true, start + RENEW);
    // It closes the watch.
    presence.report(&mut control, false, start + RENEW);
    presence.report(&mut control, false, start + 4 * RENEW);
    drop(control);
    served.join().unwrap();
    assert_eq!(
        reports.try_iter().collect::<Vec<_>>(),
        [
            report("SHA256:phone", true),
            report("SHA256:phone", true),
            report("SHA256:phone", false),
        ]
    );
    assert!(RENEW * 2 < PHONE_WATCHING_LEASE);
}

#[test]
fn a_daemon_that_takes_no_reports_is_not_sent_any() {
    let (mut control, reports, served) = daemon(Capabilities::default());
    let mut presence = Presence::default();
    presence.identified("SHA256:phone");
    presence.report(&mut control, true, Instant::now());
    presence.report(&mut control, false, Instant::now());
    drop(control);
    served.join().unwrap();
    assert_eq!(reports.try_iter().count(), 0);
}
