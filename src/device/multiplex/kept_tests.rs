//! What the end of a link's use does to the connections kept for reads. Only
//! the UI keeps any, and the tests beside this aren't built with it.

use super::*;
use crate::control::{ControlClient, ControlError};
use crate::device_service::request_tests::{proof, reply};
use crate::process::CancellationToken;
use crate::terminal_ipc::{ClientEnvelope, ServerMessage, ServerResponse, read_frame};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A device served in this process.
#[derive(Clone, Default)]
struct FixtureCarrier {
    links: Arc<AtomicUsize>,
    /// The first link takes no more connections.
    replaced: Arc<AtomicBool>,
    /// The device hears nothing more over the first link.
    silent: Arc<AtomicBool>,
    /// The device hears nothing more, and can't be reached again.
    down: Arc<AtomicBool>,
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

    fn admit(&self, _: &Device, _: bool, _: Option<std::time::SystemTime>) -> Admission {
        if self.down.load(Ordering::SeqCst) {
            Admission::Down(UnreachableReason::TimedOut)
        } else {
            Admission::Start(Plan::default())
        }
    }

    fn connect(&self, _: &Device, _: bool, _: Plan) -> Result<Link, StartFailure> {
        let first = self.links.fetch_add(1, Ordering::SeqCst) == 0;
        let replaced = self.replaced.clone();
        let file = |stream: UnixStream| File::from(OwnedFd::from(stream));
        let (input, mut sent) = UnixStream::pair().unwrap();
        let (mut delivered, device_input) = UnixStream::pair().unwrap();
        let (down, silent) = (self.down.clone(), self.silent.clone());
        thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(read @ 1..) = sent.read(&mut bytes) {
                let lost = down.load(Ordering::SeqCst) || first && silent.load(Ordering::SeqCst);
                if !lost && delivered.write_all(&bytes[..read]).is_err() {
                    break;
                }
            }
        });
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

/// The bridge of a window that works on the device `carrier` reaches.
struct Bridge {
    transport: Arc<Transport>,
    socket: PathBuf,
    worker: thread::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Bridge {
    fn over(carrier: FixtureCarrier) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let transport = Arc::new(Transport {
            carrier: Arc::new(carrier),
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
        Self {
            transport,
            socket,
            worker: thread::spawn(move || run_bridge(listener, owned)),
            _directory: directory,
        }
    }

    fn connect(&self) -> Result<ControlClient, ControlError> {
        ControlClient::connect(&self.socket)
    }

    fn end(self) {
        self.transport.kept.close();
        self.transport.cancelled.cancel();
        self.worker.join().unwrap();
    }
}

#[test]
fn what_was_kept_over_a_link_goes_when_another_replaces_it() {
    let carrier = FixtureCarrier::default();
    let bridge = Bridge::over(carrier.clone());
    let kept = &bridge.transport.kept;
    let links = || carrier.links.load(Ordering::SeqCst);

    kept.hold(bridge.connect().unwrap());
    kept.hold(bridge.connect().unwrap());
    assert_eq!((links(), kept.held()), (1, 2));

    carrier.replaced.store(true, Ordering::SeqCst);
    let over_the_new_link = bridge.connect().unwrap();
    assert_eq!((links(), kept.held()), (2, 0));
    kept.hold(over_the_new_link);
    assert_eq!(kept.held(), 1);
    bridge.end();
}

/// A read sent on one would wait for a device that no longer answers. On a
/// new connection it hears why at once.
#[test]
fn what_was_kept_over_a_link_goes_when_the_device_stops_answering() {
    let carrier = FixtureCarrier::default();
    let bridge = Bridge::over(carrier.clone());
    let kept = &bridge.transport.kept;
    kept.hold(bridge.connect().unwrap());
    assert_eq!(kept.held(), 1);

    carrier.down.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + PING_INTERVAL + PING_DEADLINE + Duration::from_secs(10);
    while kept.held() > 0 {
        assert!(Instant::now() < deadline, "it is still kept");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        carrier.links.load(Ordering::SeqCst),
        1,
        "no other link replaced it"
    );
    assert!(bridge.connect().is_err());
    let stream = bridge.transport.newest_stream().unwrap();
    assert!(matches!(
        stream.failure.lock().unwrap().unreachable,
        Some(UnreachableReason::TimedOut)
    ));
    bridge.end();
}

/// A read under way over a link that fell silent is let go once the device
/// answers over another, and one over that other isn't.
#[test]
fn a_read_over_a_silent_link_is_let_go_as_the_device_answers_on_another() {
    let carrier = FixtureCarrier::default();
    let bridge = Bridge::over(carrier.clone());
    let kept = &bridge.transport.kept;
    let given_up = CancellationToken::new();
    let _reading = bridge.connect().unwrap();
    let first = kept.link();
    let wait = kept.wait(first, &given_up);

    carrier.silent.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + PING_INTERVAL + PING_DEADLINE + Duration::from_secs(10);
    let mut others = Vec::new();
    while !given_up.is_cancelled() {
        assert!(Instant::now() < deadline, "it still waits");
        others.extend(bridge.connect());
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(carrier.links.load(Ordering::SeqCst), 2);
    assert_ne!(kept.link(), first);
    drop(wait);
    bridge.end();
}
