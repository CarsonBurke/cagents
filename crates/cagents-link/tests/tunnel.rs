//! Both ends as the processes they are, on loopback, with a stand-in for the
//! SSH server and, once, with OpenSSH itself.
use cagents_link::{
    PeerId, SETTING,
    access::{self, Access, Computer},
    failure::{Failure, reported},
    link::{self, Link},
    pairing::{
        FromPair, FromServe, Grant, Invitation, Nonce, PairingFailure, Status, ToPair, ToServe,
    },
};
use iroh::SecretKey;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{self, BufRead, BufReader, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const PROGRAM: &str = env!("CARGO_BIN_EXE_cagents-link");
const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
/// Longer than anything here waits when all is well, a failed dial included.
const PATIENCE: Duration = Duration::from_secs(20);

/// Greets first, as an SSH server does, then echoes. Counts its connections.
fn stand_in() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || {
                stream.write_all(b"SSH-2.0-test\r\n").unwrap();
                let _ = io::copy(&mut stream.try_clone().unwrap(), &mut stream);
            });
        }
    });
    (port, count)
}

/// A process that ends with the test.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One computer's files.
struct Computers {
    directory: tempfile::TempDir,
    laptop: SecretKey,
    host: SecretKey,
    udp_port: u16,
}

/// Ends the laptop's tunnel, which is a process of its own.
impl Drop for Computers {
    fn drop(&mut self) {
        // Without the link, the next to ask is what has it end.
        let _ = fs::remove_file(self.link().join("link.json"));
        if let Ok(mut tunnel) = UnixStream::connect(self.path("tunnel.sock")) {
            let _ = tunnel.set_read_timeout(Some(PATIENCE));
            let _ = tunnel.read(&mut [0]);
        }
    }
}

impl Computers {
    /// A host that lists the laptop, and a laptop linked to the host.
    fn paired(ssh_port: u16) -> Self {
        let computers = Self::strangers(ssh_port);
        computers.list(true);
        computers
    }

    /// The laptop has a link to a host that does not list it.
    fn strangers(ssh_port: u16) -> Self {
        // Free now, and unlikely to be taken before the host binds it.
        let udp_port = std::net::UdpSocket::bind((LOOPBACK, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let computers = Self {
            directory: tempfile::Builder::new()
                .prefix("cagents-link-")
                .tempdir()
                .unwrap(),
            laptop: SecretKey::generate(),
            host: SecretKey::generate(),
            udp_port,
        };
        fs::create_dir(computers.access()).unwrap();
        fs::create_dir(computers.link()).unwrap();
        computers.switch(true);
        link::write_private(
            &computers.access().join(access::ENDPOINT_KEY),
            &computers.host.to_bytes(),
        )
        .unwrap();
        link::write_private(
            &computers.link().join(link::ENDPOINT_KEY),
            &computers.laptop.to_bytes(),
        )
        .unwrap();
        computers.change(|access| access.ssh_port = ssh_port);
        computers.reach(|_| ());
        computers
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }
    fn access(&self) -> PathBuf {
        self.path("access")
    }
    fn link(&self) -> PathBuf {
        self.path("link")
    }
    fn settings(&self) -> PathBuf {
        self.path("settings.toml")
    }

    fn switch(&self, on: bool) {
        fs::write(self.settings(), format!("{SETTING} = {on}\n")).unwrap();
    }

    fn change(&self, change: impl FnOnce(&mut Access)) {
        Access::update(
            &self.access(),
            || {
                Ok(Access {
                    enabled: true,
                    ssh_port: 0,
                    udp_port: self.udp_port,
                    relays: Vec::new(),
                    addresses: Vec::new(),
                    computers: Vec::new(),
                })
            },
            change,
        )
        .unwrap();
    }

    fn list(&self, listed: bool) {
        self.change(|access| {
            access.computers.clear();
            if listed {
                access.computers.push(Computer {
                    id: id(&self.laptop),
                    name: "laptop".into(),
                    ssh_key: String::new(),
                    paired: 0,
                });
            }
        });
    }

    /// Saves the laptop's link after `change`.
    fn reach(&self, change: impl FnOnce(&mut Link)) {
        let mut link = Link {
            peer: id(&self.host),
            user: "me".into(),
            relays: Vec::new(),
            addresses: vec![SocketAddr::from((LOOPBACK, self.udp_port))],
        };
        change(&mut link);
        link.write(&self.link()).unwrap();
    }

    fn serve(&self) -> Process {
        let process = Process(
            Command::new(PROGRAM)
                .args(["serve", "--access"])
                .arg(self.access())
                .arg("--socket")
                .arg(self.path("serve.sock"))
                .arg("--settings")
                .arg(self.settings())
                .spawn()
                .unwrap(),
        );
        eventually("the host to serve", || self.ask_serve().is_some());
        process
    }

    fn ask_serve(&self) -> Option<Lines<UnixStream, UnixStream>> {
        let stream = UnixStream::connect(self.path("serve.sock")).ok()?;
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut lines = Lines {
            read: BufReader::new(stream.try_clone().unwrap()),
            write: stream,
        };
        lines.send(&ToServe::Status);
        matches!(lines.receive(), FromServe::Status(_)).then_some(lines)
    }

    fn status(&self) -> Status {
        let mut serve = self.ask_serve().unwrap();
        serve.send(&ToServe::Status);
        match serve.receive() {
            FromServe::Status(status) => status,
            other => panic!("{other:?}"),
        }
    }

    fn reload(&self) {
        let mut serve = self.ask_serve().unwrap();
        serve.send(&ToServe::Reload);
        assert_eq!(serve.receive::<FromServe>(), FromServe::Reloaded);
    }

    fn connect_command(&self, linger: u64) -> String {
        format!(
            "'{PROGRAM}' connect --link '{}' --socket '{}' --settings '{}' --linger {linger}",
            self.link().display(),
            self.path("tunnel.sock").display(),
            self.settings().display(),
        )
    }

    /// What SSH gets from its ProxyCommand: a socket, or a line on stderr.
    fn connect(&self) -> Result<UnixStream, String> {
        self.connect_lingering(5)
    }

    fn connect_lingering(&self, linger: u64) -> Result<UnixStream, String> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("exec {}", self.connect_command(linger)))
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
            .wait_with_output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        if output.status.success() {
            let stream = received(&ours);
            stream.set_read_timeout(Some(PATIENCE)).unwrap();
            Ok(stream)
        } else {
            Err(reported(&stderr).map_or(stderr, |failure| failure.to_string()))
        }
    }

    fn refused(&self, failure: Failure) {
        assert_eq!(self.connect().unwrap_err(), failure.to_string());
    }
}

fn id(key: &SecretKey) -> PeerId {
    PeerId::new(*key.public().as_bytes())
}

/// The descriptor passed over `socket`.
fn received(socket: &UnixStream) -> UnixStream {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0];
    let read = recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut byte)],
        &mut control,
        RecvFlags::empty(),
    )
    .unwrap();
    assert_eq!(read.bytes, 1);
    let descriptor = control
        .drain()
        .find_map(|message| match message {
            RecvAncillaryMessage::ScmRights(mut rights) => rights.next(),
            _ => None,
        })
        .expect("a descriptor");
    descriptor.into()
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < PATIENCE, "waited too long for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Reads the greeting and has `text` echoed.
fn converse(stream: &mut UnixStream, text: &str) {
    let mut greeting = [0; 14];
    stream.read_exact(&mut greeting).unwrap();
    assert_eq!(&greeting, b"SSH-2.0-test\r\n");
    echo(stream, text);
}

fn echo(stream: &mut UnixStream, text: &str) {
    stream.write_all(text.as_bytes()).unwrap();
    let mut echoed = vec![0; text.len()];
    stream.read_exact(&mut echoed).unwrap();
    assert_eq!(echoed, text.as_bytes());
}

fn ended(stream: &mut UnixStream) -> bool {
    matches!(stream.read(&mut [0; 16]), Ok(0))
}

struct Lines<R: Read, W> {
    read: BufReader<R>,
    write: W,
}

impl<R: Read, W: Write> Lines<R, W> {
    fn send(&mut self, message: &impl Serialize) {
        let mut line = serde_json::to_vec(message).unwrap();
        line.push(b'\n');
        self.write.write_all(&line).unwrap();
    }

    fn receive<T: DeserializeOwned>(&mut self) -> T {
        let mut line = String::new();
        self.read.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{line:?}: {error}"))
    }
}

#[test]
fn everything_that_connects_to_a_computer_shares_one_tunnel() {
    let (port, reached) = stand_in();
    let computers = Computers::paired(port);
    let _host = computers.serve();
    // At once, as the windows of a computer that just woke would.
    let streams: Vec<_> = thread::scope(|scope| {
        let connecting: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| computers.connect().unwrap()))
            .collect();
        connecting
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect()
    });
    for (index, mut stream) in streams.into_iter().enumerate() {
        converse(&mut stream, &format!("hello from {index}"));
        // Ending its output ends the other computer's, and then its own.
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(ended(&mut stream));
    }
    assert_eq!(reached.load(Ordering::SeqCst), 4);
    assert_eq!(computers.status().connected, [id(&computers.laptop)]);
}

#[test]
fn a_computer_that_is_not_listed_never_reaches_the_ssh_server() {
    let (port, reached) = stand_in();
    let computers = Computers::strangers(port);
    let _host = computers.serve();
    computers.refused(Failure::Refused);
    // A list that cannot be read lists nobody.
    computers.list(true);
    fs::write(computers.access().join("access.json"), "{").unwrap();
    computers.refused(Failure::Refused);
    assert_eq!(reached.load(Ordering::SeqCst), 0);
}

#[test]
fn removing_a_computer_ends_what_it_has_open() {
    let (port, _) = stand_in();
    let computers = Computers::paired(port);
    let _host = computers.serve();
    let mut stream = computers.connect().unwrap();
    converse(&mut stream, "before");
    computers.list(false);
    computers.reload();
    assert!(ended(&mut stream));
    computers.refused(Failure::Refused);

    // And the same without anything telling the host.
    computers.list(true);
    let mut stream = computers.connect().unwrap();
    converse(&mut stream, "again");
    computers.list(false);
    assert!(ended(&mut stream));
}

#[test]
fn nothing_connects_while_links_are_off() {
    let (port, reached) = stand_in();
    let computers = Computers::paired(port);
    let _host = computers.serve();
    let mut stream = computers.connect().unwrap();
    converse(&mut stream, "on");
    computers.switch(false);
    assert!(ended(&mut stream));
    computers.refused(Failure::Off);
    assert_eq!(reached.load(Ordering::SeqCst), 1);
}

#[test]
fn a_computer_without_an_ssh_server_says_so() {
    let (port, _) = stand_in();
    let computers = Computers::paired(port);
    let _host = computers.serve();
    // Bound and not listening, so that nothing else takes the port.
    let socket = rustix::net::socket(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::STREAM,
        None,
    )
    .unwrap();
    rustix::net::bind(&socket, &SocketAddr::from((LOOPBACK, 0))).unwrap();
    let silent = SocketAddr::try_from(rustix::net::getsockname(&socket).unwrap()).unwrap();
    computers.change(|access| access.ssh_port = silent.port());
    computers.refused(Failure::NoSshServer);
    // Noticed as soon as one runs, through the same tunnel.
    computers.change(|access| access.ssh_port = port);
    converse(&mut computers.connect().unwrap(), "now");
}

#[test]
fn a_different_computer_at_the_address_is_not_the_one_asked_for() {
    let (port, reached) = stand_in();
    let computers = Computers::paired(port);
    let _host = computers.serve();
    computers.reach(|link| link.peer = id(&SecretKey::generate()));
    computers.refused(Failure::NoAnswer);
    assert_eq!(reached.load(Ordering::SeqCst), 0);
}

#[test]
fn a_computer_that_vanished_is_reached_again_once_it_is_back() {
    let (port, _) = stand_in();
    let computers = Computers::paired(port);
    let host = computers.serve();
    converse(&mut computers.connect().unwrap(), "before");
    // Killed, so nothing tells the laptop's tunnel.
    drop(host);
    computers.refused(Failure::NoAnswer);
    let _host = computers.serve();
    converse(&mut computers.connect().unwrap(), "after");
}

#[test]
fn a_tunnel_ends_when_unused_and_the_next_connection_starts_another() {
    let (port, _) = stand_in();
    let computers = Computers::paired(port);
    let _host = computers.serve();
    for _ in 0..2 {
        converse(&mut computers.connect_lingering(1).unwrap(), "hello");
        eventually("the tunnel to end", || {
            !computers.path("tunnel.sock").exists()
        });
    }
    // One left by a tunnel that was killed is no obstacle.
    drop(std::os::unix::net::UnixListener::bind(computers.path("tunnel.sock")).unwrap());
    converse(&mut computers.connect().unwrap(), "hello");
}

#[test]
fn pairing_again_does_not_leave_the_next_connection_to_the_old_tunnel() {
    let (port, _) = stand_in();
    let mut computers = Computers::paired(port);
    let _host = computers.serve();
    let mut before = computers.connect().unwrap();
    converse(&mut before, "before");
    // The same link, but for the key in it, as when the two pair again.
    computers.laptop = SecretKey::generate();
    link::write_private(
        &computers.link().join(link::ENDPOINT_KEY),
        &computers.laptop.to_bytes(),
    )
    .unwrap();
    computers.list(true);
    converse(&mut computers.connect().unwrap(), "after");
    assert!(ended(&mut before));
}

#[test]
fn a_missing_or_broken_link_is_said_to_be_so() {
    let computers = Computers::strangers(1);
    fs::write(computers.link().join("link.json"), "{}").unwrap();
    computers.refused(Failure::Unreadable);
    fs::remove_file(computers.link().join("link.json")).unwrap();
    computers.refused(Failure::NotPaired);
}

/// A relay on loopback that admits only these two computers.
async fn relay(port: u16, admitted: [PeerId; 2]) -> iroh_relay::server::Server {
    use iroh_relay::server::{
        Access, AccessControl, ClientRequest, RelayConfig, Server, ServerConfig,
    };
    #[derive(Debug)]
    struct Admitted([PeerId; 2]);
    impl AccessControl for Admitted {
        async fn on_connect(&self, request: &ClientRequest) -> Access {
            if self
                .0
                .contains(&PeerId::new(*request.endpoint_id().as_bytes()))
            {
                Access::Allow
            } else {
                Access::Deny { reason: None }
            }
        }
    }
    let mut relay = RelayConfig::new((LOOPBACK, port));
    relay.access = Arc::new(Admitted(admitted));
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    Server::spawn(config).await.unwrap()
}

#[test]
fn a_relay_carries_computers_that_have_no_address_for_each_other() {
    let (port, _) = stand_in();
    let computers = Computers::paired(port);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let admitted = [id(&computers.laptop), id(&computers.host)];
    let first = runtime.block_on(relay(0, admitted));
    let relay_port = first.http_addr().unwrap().port();
    let url = format!("http://{LOOPBACK}:{relay_port}/");
    computers.change(|access| access.relays = vec![url.clone()]);
    computers.reach(|link| {
        link.addresses.clear();
        link.relays = vec![url.clone()];
    });
    let _host = computers.serve();
    eventually("the relay", || computers.status().relays[0].connected);
    converse(&mut computers.connect().unwrap(), "relayed");

    // The relay going away and coming back is an outage like any other.
    runtime.block_on(first.shutdown()).unwrap();
    eventually("the relay to be missed", || {
        !computers.status().relays[0].connected
    });
    let _second = runtime.block_on(relay(relay_port, admitted));
    eventually("the relay to return", || {
        computers.status().relays[0].connected
    });
    converse(&mut computers.connect().unwrap(), "relayed again");
}

const SSH_KEY: &str = "ssh-ed25519 AAAA";

struct Pairing {
    process: Process,
    lines: Lines<ChildStdout, ChildStdin>,
}

impl Pairing {
    fn start(computers: &Computers, invitation: &str) -> Self {
        let mut process = Process(
            Command::new(PROGRAM)
                .args(["pair", "--link"])
                .arg(computers.link())
                .arg("--settings")
                .arg(computers.settings())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut lines = Lines {
            read: BufReader::new(process.0.stdout.take().unwrap()),
            write: process.0.stdin.take().unwrap(),
        };
        lines.send(&ToPair::Start {
            invitation: Invitation::decode(invitation).unwrap(),
            name: "laptop".into(),
            ssh_key: SSH_KEY.into(),
        });
        Self { process, lines }
    }

    fn failed(mut self) -> PairingFailure {
        let failure = match self.lines.receive() {
            FromPair::Failed { reason } => reason,
            other => panic!("{other:?}"),
        };
        assert!(self.process.0.wait().unwrap().success());
        failure
    }

    fn code(&mut self) -> String {
        match self.lines.receive() {
            FromPair::Code { code } => code,
            other => panic!("{other:?}"),
        }
    }
}

fn invite(computers: &Computers) -> (Lines<UnixStream, UnixStream>, String) {
    let mut serve = computers.ask_serve().unwrap();
    serve.send(&ToServe::Invite {
        name: "studio".into(),
    });
    match serve.receive() {
        FromServe::Invitation { text } => (serve, text),
        other => panic!("{other:?}"),
    }
}

fn requested(serve: &mut Lines<UnixStream, UnixStream>, from: PeerId) -> String {
    match serve.receive() {
        FromServe::Request {
            id,
            name,
            ssh_key,
            code,
        } => {
            assert_eq!((id, &*name, &*ssh_key), (from, "laptop", SSH_KEY));
            code
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn two_computers_pair_once_both_people_confirm_the_code() {
    let computers = Computers::strangers(1);
    let _host = computers.serve();
    let (mut serve, text) = invite(&computers);
    let mut laptop = Pairing::start(&computers, &text);
    assert_eq!(
        requested(&mut serve, id(&computers.laptop)),
        laptop.code(),
        "both show the same code"
    );
    // The secret works once, even before anyone has answered.
    let second = Pairing::start(&computers, &text);
    assert_eq!(second.failed(), PairingFailure::InvitationClosed);

    laptop.lines.send(&ToPair::Confirm);
    serve.send(&ToServe::Answer { accept: true });
    assert_eq!(serve.receive::<FromServe>(), FromServe::Confirmed);
    let grant = Grant {
        user: "me".into(),
        host_keys: vec!["ssh-ed25519 BBBB".into()],
        relays: Vec::new(),
        addresses: vec![SocketAddr::from((LOOPBACK, computers.udp_port))],
    };
    serve.send(&ToServe::Grant(grant.clone()));
    assert_eq!(
        laptop.lines.receive::<FromPair>(),
        FromPair::Accepted(grant)
    );
    laptop.lines.send(&ToPair::Saved);
    assert_eq!(serve.receive::<FromServe>(), FromServe::Saved);
    serve.send(&ToServe::Listed);
    assert_eq!(serve.receive::<FromServe>(), FromServe::Paired);
    assert_eq!(laptop.lines.receive::<FromPair>(), FromPair::Paired);
}

#[test]
fn either_person_can_decline() {
    let computers = Computers::strangers(1);
    let _host = computers.serve();

    let (mut serve, text) = invite(&computers);
    let mut laptop = Pairing::start(&computers, &text);
    requested(&mut serve, id(&computers.laptop));
    laptop.code();
    laptop.lines.send(&ToPair::Confirm);
    serve.send(&ToServe::Answer { accept: false });
    let failed = FromServe::Failed {
        reason: PairingFailure::Declined,
    };
    assert_eq!(serve.receive::<FromServe>(), failed);
    assert_eq!(laptop.failed(), PairingFailure::Declined);

    let (mut serve, text) = invite(&computers);
    let mut laptop = Pairing::start(&computers, &text);
    requested(&mut serve, id(&computers.laptop));
    laptop.code();
    // The command there was ended.
    drop(laptop.lines);
    assert_eq!(serve.receive::<FromServe>(), failed);
}

#[test]
fn only_the_open_invitations_secret_pairs() {
    let computers = Computers::strangers(1);
    let _host = computers.serve();
    let (serve, text) = invite(&computers);
    let mut guess = Invitation::decode(&text).unwrap();
    guess.secret = Nonce::random().unwrap();
    let guess = Pairing::start(&computers, &guess.encode().unwrap());
    assert_eq!(guess.failed(), PairingFailure::InvitationClosed);

    // A wrong guess leaves it open, and ending the command closes it.
    let mut right = Pairing::start(&computers, &text);
    right.code();
    drop(right);
    drop(serve);
    let (serve, text) = invite(&computers);
    drop(serve);
    eventually("the invitation to close", || {
        Pairing::start(&computers, &text).failed() == PairingFailure::InvitationClosed
    });
}

/// OpenSSH's own client and server, each unprivileged, through the tunnel.
#[test]
fn openssh_connects_through_the_tunnel() {
    let sshd = Path::new("/usr/sbin/sshd");
    if !sshd.exists() {
        assert!(std::env::var_os("CI").is_none(), "CI has no {sshd:?}");
        eprintln!("skipped: no {}", sshd.display());
        return;
    }
    let port = TcpListener::bind((LOOPBACK, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let computers = Computers::paired(port);
    for key in ["host_key", "id_ed25519"] {
        let made = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(computers.path(key))
            .status()
            .unwrap();
        assert!(made.success());
    }
    let public = |key: &str| fs::read_to_string(computers.path(key)).unwrap();
    fs::write(computers.path("authorized_keys"), public("id_ed25519.pub")).unwrap();
    fs::write(
        computers.path("known_hosts"),
        format!("studio {}", public("host_key.pub")),
    )
    .unwrap();
    let mut server = Command::new(sshd);
    server.args(["-D", "-e", "-f", "/dev/null", "-p", &port.to_string()]);
    for (option, value) in [
        ("ListenAddress", LOOPBACK.to_string()),
        ("HostKey", computers.path("host_key").display().to_string()),
        (
            "AuthorizedKeysFile",
            computers.path("authorized_keys").display().to_string(),
        ),
        ("StrictModes", "no".into()),
        ("UsePAM", "no".into()),
        ("PidFile", "none".into()),
    ] {
        server.arg("-o").arg(format!("{option}={value}"));
    }
    let _server = Process(server.stderr(Stdio::null()).spawn().unwrap());
    eventually("sshd", || {
        std::net::TcpStream::connect((LOOPBACK, port)).is_ok()
    });
    let _host = computers.serve();

    let ssh = |command: &str| {
        let mut ssh = Command::new("ssh");
        ssh.env("SHELL", "/bin/sh").args(["-F", "none"]);
        for (option, value) in [
            ("ProxyCommand", computers.connect_command(5)),
            ("ProxyUseFdpass", "yes".into()),
            ("BatchMode", "yes".into()),
            ("HostKeyAlias", "studio".into()),
            ("StrictHostKeyChecking", "yes".into()),
            (
                "UserKnownHostsFile",
                computers.path("known_hosts").display().to_string(),
            ),
            (
                "IdentityFile",
                computers.path("id_ed25519").display().to_string(),
            ),
            ("IdentitiesOnly", "yes".into()),
            ("IdentityAgent", "none".into()),
        ] {
            ssh.arg("-o").arg(format!("{option}={value}"));
        }
        ssh.args(["--", "studio", command]).output().unwrap()
    };
    // More than any buffer on the way holds.
    let output = ssh("head -c 3000000 /dev/zero; echo done >&2; exit 7");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(7), "{stderr}");
    assert_eq!(output.stdout.len(), 3_000_000);
    assert!(stderr.contains("done"), "{stderr}");

    computers.list(false);
    computers.reload();
    let output = ssh("true");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(reported(&stderr), Some(Failure::Refused), "{stderr}");
}
