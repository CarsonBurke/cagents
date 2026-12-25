//! What a replaced link does to the connections kept for reads. Only the UI
//! keeps any, and the tests beside this aren't built with it.

use super::*;
use crate::control::ControlClient;
use crate::device_service::request_tests::{proof, reply};
use crate::terminal_ipc::{ClientEnvelope, ServerMessage, ServerResponse, read_frame};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A device served in this process, whose first link stops taking connections
/// once `replaced`.
struct FixtureCarrier {
    links: Arc<AtomicUsize>,
    replaced: Arc<AtomicBool>,
}

struct FixtureLink;

impl LinkLifecycle for FixtureLink {
    fn finish(self: Box<Self>, _: &Transport, _: &StreamStatus, _: Greeting) -> LinkEnd {
        LinkEnd::Failed(StreamFailure::default())
    }
}

impl Carrier for FixtureCarrier {
    fn diagnostics(&self) -> CarrierDiagnostics {
        CarrierDiagnostics::Ssh
    }

    fn connect(&self, _: &Device, _: bool, _: Plan) -> Result<Link, StartFailure> {
        let first = self.links.fetch_add(1, Ordering::SeqCst) == 0;
        let replaced = self.replaced.clone();
        let file = |stream: UnixStream| File::from(OwnedFd::from(stream));
        let (input, device_input) = UnixStream::pair().unwrap();
        let (device_output, output) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            let stale = move || first && replaced.load(Ordering::SeqCst);
            let _ = serve(
                file(device_input),
                file(device_output),
                Arc::new(daemon),
                stale,
            );
        });
        Ok(Link {
            input: file(input),
            output: file(output),
            diagnostics: CarrierDiagnostics::Ssh,
            peer_reached: false,
            lifecycle: Box::new(FixtureLink),
        })
    }
}

/// A daemon that greets each connection.
fn daemon() -> Result<UnixStream, Refusal> {
    let (ours, mut daemon) = UnixStream::pair().unwrap();
    thread::spawn(move || {
        while let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut daemon) {
            let response = ServerResponse::Connected {
                proof: proof(),
                resumed: vec![],
            };
            reply(&mut daemon, &request, ServerMessage::Response { response });
        }
    });
    Ok(ours)
}

#[test]
fn what_was_kept_over_a_link_goes_when_another_replaces_it() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let links = Arc::new(AtomicUsize::new(0));
    let replaced = Arc::new(AtomicBool::new(false));
    let transport = Arc::new(Transport {
        carrier: Arc::new(FixtureCarrier {
            links: links.clone(),
            replaced: replaced.clone(),
        }),
        device: Device {
            name: "fixture".into(),
            host: "fixture".into(),
            executable: "cagents".into(),
        },
        no_start: false,
        directory: directory.path().to_path_buf(),
        pool: Arc::default(),
        paused: Mutex::new(None),
        accept_error: Mutex::new(None),
        stream: Mutex::new(None),
        kept: Arc::default(),
        cancelled: Cancellation::new().unwrap(),
    });
    let owned = transport.clone();
    let bridge = thread::spawn(move || run_bridge(listener, owned));
    let connect = || ControlClient::connect(&socket).unwrap();
    let kept = &transport.kept;

    kept.hold(connect());
    kept.hold(connect());
    assert_eq!((links.load(Ordering::SeqCst), kept.held()), (1, 2));

    replaced.store(true, Ordering::SeqCst);
    let over_the_new_link = connect();
    assert_eq!((links.load(Ordering::SeqCst), kept.held()), (2, 0));
    kept.hold(over_the_new_link);
    assert_eq!(kept.held(), 1);

    kept.close();
    transport.cancelled.cancel();
    bridge.join().unwrap();
}
