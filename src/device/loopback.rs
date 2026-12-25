//! Links to a server on the device's own loopback, such as the
//! `http://localhost:5173` a development server there prints.
//!
//! In a device's window such a link means the device. Opened as it is, it
//! would reach this computer, or nothing. So the window listens on this
//! computer's loopback, on the same port where that is free, and carries each
//! connection to the device through SSH, which already lets this user reach
//! any port of theirs there.
//!
//! Only an address the window opens starts one, for that port alone: a link
//! or a typed address, the page a browser pane saved as the pane starts, or
//! one it goes back or forward to. It listens on loopback addresses only and
//! lasts as long as the window. Each connection is an `ssh -W` of its own,
//! through the master the window's sessions share, so nothing is left
//! forwarding in a master that outlives the window, and nothing has to run on
//! the device.
//!
//! A sign-in that a program on the device started ends the same way: the
//! provider's page sends the browser to a loopback port, where the program
//! listens. [`open_login`] carries that one port, for that one sign-in.
use super::*;
use std::{
    collections::HashMap,
    fmt::Write as _,
    future::Future,
    net::{Ipv4Addr, Ipv6Addr, TcpListener},
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::TcpStream,
    sync::{Notify, Semaphore},
};
use url::{Host, Url};

/// Connections carried at once for one port. A browser opens six to a host,
/// and a page's sockets a few more; each is a process here.
const CONNECTIONS: usize = 48;
/// The most of what SSH says that is kept: the end, where its reason is.
const SAID_LIMIT: usize = 4096;
/// How long SSH's reason and the request may still take to be read once its
/// side has ended.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// How long the device may send nothing to a client that says no more. One
/// that closed looks the same until something is written to it, and a server
/// with nothing to say would keep its connection for good.
const CLIENT_LEFT: Duration = Duration::from_secs(5 * 60);
/// How long a port opened for a sign-in waits for the browser to come back
/// with it, since the person last pressed its link.
pub const LOGIN_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long it stays once the program there has answered, for the page it
/// may send the browser on to.
const LOGIN_DONE: Duration = Duration::from_secs(10);
/// The first port a program can listen on without being an administrator.
const FIRST_OPEN_PORT: u16 = 1024;

/// Where on the device a link leads.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Destination {
    /// As the device's SSH server resolves it: `localhost` finds a server
    /// that listens on only one of the two loopback addresses.
    address: String,
    port: u16,
}

impl Destination {
    fn of(url: &Url) -> Option<Self> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let address = match url.host()? {
            Host::Domain(name) => {
                let name = name.trim_end_matches('.');
                (name == "localhost" || name.ends_with(".localhost"))
                    .then(|| "localhost".to_owned())?
            }
            // Servers print the address they listen on, which may be all.
            Host::Ipv4(ip) if ip.is_unspecified() || ip == Ipv4Addr::LOCALHOST => {
                "localhost".into()
            }
            Host::Ipv6(ip) if ip.is_unspecified() || ip.is_loopback() => "localhost".into(),
            Host::Ipv4(ip) if ip.is_loopback() => ip.to_string(),
            _ => return None,
        };
        Some(Self {
            address,
            port: url.port_or_known_default()?,
        })
    }

    /// Where `url`, a page that signs a person in, sends the browser once
    /// they have, if that is a program on the computer that wrote the link:
    /// its `redirect_uri`, and whether that speaks plain HTTP.
    ///
    /// Without a port of its own, or on one only an administrator's program
    /// can take, nobody listens: such a link expects the person to copy the
    /// address the browser fails to open.
    fn returned_to(url: &Url) -> Option<(Self, bool)> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let (_, returned) = url.query_pairs().find(|(name, _)| name == "redirect_uri")?;
        let returned = Url::parse(&returned).ok()?;
        returned.port().filter(|port| *port >= FIRST_OPEN_PORT)?;
        let there = Self::of(&returned).filter(|there| there.address == "localhost")?;
        Some((there, returned.scheme() == "http"))
    }
}

/// The port here for each of the devices' this process carries, and since
/// when. No two of them share one.
static CARRIED: LazyLock<Mutex<HashMap<(String, Destination), (u16, Instant)>>> =
    LazyLock::new(Default::default);

/// The devices' ports this process carries for a sign-in alone, each on the
/// same port here. One the person then opens as a link moves to [`CARRIED`].
/// Locked after that, where both are.
static LOGINS: LazyLock<Mutex<HashMap<(String, Destination), Login>>> =
    LazyLock::new(Default::default);

struct Login {
    since: Instant,
    /// The person pressed its link again, so it waits anew.
    renewed: bool,
    /// Told of that, and of a move to [`CARRIED`].
    pressed: Arc<Notify>,
}

/// A link to the device's loopback, made to work here.
pub struct Opened {
    /// What to open.
    pub url: Url,
    /// The port there and the one here, where they had to differ.
    pub moved: Option<(u16, u16)>,
    /// Whether the address as it was given leads there too.
    pub led: bool,
    /// When the port here began to lead to the device's.
    pub since: Instant,
    /// Carries the port's connections until it is dropped. `None` when the
    /// window does already.
    pub carry: Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>,
}

/// Whether `url` leads to the loopback of the computer it was written on.
pub fn is_loopback(url: &Url) -> bool {
    Destination::of(url).is_some()
}

/// Makes `url`, a link to `device`'s loopback, reachable from this computer.
/// The port here is taken at once; connections wait for `carry` to run.
pub fn open(device: &Device, url: &Url) -> io::Result<Opened> {
    let destination = Destination::of(url).ok_or(io::ErrorKind::InvalidInput)?;
    let there = destination.port;
    let key = (device.host.clone(), destination.clone());
    let mut carried = CARRIED.lock().unwrap_or_else(|p| p.into_inner());
    // A browser takes `0.0.0.0` for an address listened on here. Another of
    // the loopback's, such as `127.0.1.1`, is not.
    let listened = destination.address == "localhost";
    if !carried.contains_key(&key)
        && let Some(login) = lock_logins().remove(&key)
    {
        login.pressed.notify_one();
        carried.insert(key.clone(), (there, login.since));
    }
    let (here, since, carry) = match carried.get(&key) {
        Some(&(here, since)) => (here, since, None),
        None => {
            let (here, listeners) = listen(there)?;
            let since = Instant::now();
            carried.insert(key, (here, since));
            let ends = Ends {
                device: device.clone(),
                destination,
                plain: url.scheme() == "http",
                answered: Notify::new(),
            };
            let carry = carry(listeners, Arc::new(ends));
            (here, since, Some(Box::pin(carry) as _))
        }
    };
    Ok(Opened {
        url: reaching(url, here)?,
        moved: (here != there).then_some((there, here)),
        led: listened && here == there,
        since,
        carry,
    })
}

fn lock_logins() -> std::sync::MutexGuard<'static, HashMap<(String, Destination), Login>> {
    LOGINS.lock().unwrap_or_else(|p| p.into_inner())
}

/// The port of a sign-in, open here for the browser to come back to.
pub struct OpenedLogin {
    pub port: u16,
    /// Carries the port's connections until the sign-in is done or
    /// [`LOGIN_LIMIT`] has passed; dropped, it closes the port. `None` when
    /// an earlier press of the link does already.
    pub carry: Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>,
}

/// Why a sign-in can't come back to `port`.
#[derive(Debug)]
pub struct LoginRefused {
    pub port: u16,
    /// [`io::ErrorKind::AddrInUse`] where a program here has it.
    pub error: io::Error,
}

/// Makes the program on `device` that waits for `url`'s sign-in reachable
/// where the browser is sent once it is done. `None` where nothing has to be
/// opened: `url` names no such program, or its port leads there already.
///
/// The provider sends the browser to the port `url` names, so it is that one
/// here or none.
pub fn open_login(device: &Device, url: &Url) -> Result<Option<OpenedLogin>, LoginRefused> {
    let Some((destination, plain)) = Destination::returned_to(url) else {
        return Ok(None);
    };
    let port = destination.port;
    let key = (device.host.clone(), destination.clone());
    let carried = CARRIED.lock().unwrap_or_else(|p| p.into_inner());
    if carried.get(&key).is_some_and(|(here, _)| *here == port) {
        return Ok(None);
    }
    let mut logins = lock_logins();
    if let Some(login) = logins.get_mut(&key) {
        login.renewed = true;
        login.pressed.notify_one();
        return Ok(Some(OpenedLogin { port, carry: None }));
    }
    let (_, listeners) = listen_on(port).map_err(|error| LoginRefused { port, error })?;
    let ends = Ends {
        device: device.clone(),
        destination,
        plain,
        answered: Notify::new(),
    };
    let turn = Turn::take(&mut logins, key);
    Ok(Some(OpenedLogin {
        port,
        carry: Some(Box::pin(carry_login(listeners, ends, turn))),
    }))
}

/// One sign-in's hold on its entry in [`LOGINS`], which ends with it.
struct Turn {
    key: (String, Destination),
    pressed: Arc<Notify>,
    /// Its entry is gone, and another sign-in may have one by the same key.
    closed: bool,
}

enum Next {
    /// Wait for the sign-in from the start.
    Again,
    /// The port is the window's now.
    Kept,
    Close,
}

impl Turn {
    fn take(
        logins: &mut HashMap<(String, Destination), Login>,
        key: (String, Destination),
    ) -> Self {
        let pressed = Arc::new(Notify::new());
        logins.insert(
            key.clone(),
            Login {
                since: Instant::now(),
                renewed: false,
                pressed: Arc::clone(&pressed),
            },
        );
        Self {
            key,
            pressed,
            closed: false,
        }
    }

    /// Waits until the port has served its sign-in: `answered` hears the
    /// program there answer.
    async fn over(&mut self, answered: &Notify) {
        loop {
            let returned = async {
                let first = tokio::time::timeout(LOGIN_LIMIT, answered.notified());
                if first.await.is_ok() {
                    tokio::time::sleep(LOGIN_DONE).await;
                }
            };
            let over = tokio::select! {
                () = self.pressed.notified() => false,
                () = returned => true,
            };
            match self.next(over) {
                Next::Again => {}
                Next::Kept => std::future::pending::<()>().await,
                Next::Close => return,
            }
        }
    }

    fn next(&mut self, over: bool) -> Next {
        let mut logins = lock_logins();
        let Some(login) = logins.get_mut(&self.key) else {
            return Next::Kept;
        };
        if std::mem::take(&mut login.renewed) || !over {
            return Next::Again;
        }
        logins.remove(&self.key);
        self.closed = true;
        Next::Close
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.closed {
            lock_logins().remove(&self.key);
        }
    }
}

/// [`carry`], until `turn` is over.
async fn carry_login(listeners: Vec<TcpListener>, ends: Ends, mut turn: Turn) {
    let ends = Arc::new(ends);
    tokio::select! {
        () = carry(listeners, Arc::clone(&ends)) => {}
        () = turn.over(&ends.answered) => {}
    }
}

/// [`open`], for an address a browser here shows or was given. Its port may
/// already be the one here that stands for one of `device`'s, on which it
/// leads there as it is.
pub fn open_shown(device: &Device, url: &Url) -> io::Result<Opened> {
    let shown = Destination::of(url).ok_or(io::ErrorKind::InvalidInput)?;
    let Some((_, since)) = stood_for(device, &shown) else {
        return open(device, url);
    };
    Ok(Opened {
        url: reaching(url, shown.port)?,
        moved: None,
        led: true,
        since,
        carry: None,
    })
}

/// `url` as it leads to `device` from here already, or `None` for an address
/// on its loopback whose port isn't carried. Opens nothing.
pub fn carried(device: &Device, url: &Url) -> Option<Url> {
    let Some(shown) = Destination::of(url) else {
        return Some(url.clone());
    };
    let here = if stood_for(device, &shown).is_some() {
        shown.port
    } else {
        let carried = CARRIED.lock().unwrap_or_else(|p| p.into_inner());
        carried.get(&(device.host.clone(), shown))?.0
    };
    reaching(url, here).ok()
}

/// Where on `device` the port here of `shown` leads, and since when, if it
/// stands for one of the device's.
fn stood_for(device: &Device, shown: &Destination) -> Option<(Destination, Instant)> {
    if shown.address != "localhost" {
        return None;
    }
    CARRIED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|((host, _), (here, _))| *host == device.host && *here == shown.port)
        .map(|((_, there), (_, since))| (there.clone(), *since))
}

/// `url`, which a browser here shows, as it is written on `device`: what
/// [`open`] leads here from, now or in a window whose ports here differ.
pub fn written(device: &Device, url: &Url) -> Url {
    let mut written = url.clone();
    if let Some((there, _)) = Destination::of(url).and_then(|shown| stood_for(device, &shown)) {
        // Neither can fail: a web address takes any port, and any IP address.
        let _ = written.set_port(Some(there.port));
        if there.address != "localhost" {
            let _ = written.set_host(Some(&there.address));
        }
    }
    written
}

/// `url` as it leads to `port` of this computer's loopback.
fn reaching(url: &Url, port: u16) -> io::Result<Url> {
    let mut url = url.clone();
    // A page's origin stays what the server expects where it can. Only these
    // listen here.
    let listens = match url.host() {
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        Some(Host::Domain(_)) => true,
        None => false,
    };
    if !listens {
        url.set_host(Some("localhost"))
            .map_err(|_| io::ErrorKind::InvalidInput)?;
    }
    if url.port_or_known_default() != Some(port) {
        url.set_port(Some(port))
            .map_err(|()| io::ErrorKind::InvalidInput)?;
    }
    Ok(url)
}

/// Listens on this computer's loopback, on `wanted` where it is free. Both
/// addresses are taken: with one left to another server here, a browser that
/// tries it first would open that server's page instead of the device's.
fn listen(wanted: u16) -> io::Result<(u16, Vec<TcpListener>)> {
    /// A port free on one address and not on the other is rare.
    const TRIES: usize = 8;
    let mut found = listen_on(wanted);
    for _ in 0..TRIES {
        if found.is_ok() {
            break;
        }
        found = listen_on(0);
    }
    found
}

/// Listens on `port` of both loopback addresses here, or on any free one for
/// zero, unless either has a server already.
fn listen_on(port: u16) -> io::Result<(u16, Vec<TcpListener>)> {
    let four = cagents_os::loopback::listen((Ipv4Addr::LOCALHOST, port).into())?;
    let port = four.local_addr()?.port();
    let mut listeners = vec![four];
    match cagents_os::loopback::listen((Ipv6Addr::LOCALHOST, port).into()) {
        Ok(six) => listeners.push(six),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => return Err(error),
        // This computer has no IPv6 loopback, so nothing else is there.
        Err(_) => {}
    }
    for listener in &listeners {
        listener.set_nonblocking(true)?;
    }
    Ok((port, listeners))
}

/// What a carried port connects to.
struct Ends {
    device: Device,
    destination: Destination,
    /// Whether the port speaks plain HTTP, so a failure can be a page.
    plain: bool,
    /// Tells whoever waits each time the server there begins to answer.
    answered: Notify,
}

async fn carry(listeners: Vec<TcpListener>, ends: Arc<Ends>) {
    let room = Arc::new(Semaphore::new(CONNECTIONS));
    let mut accepting = tokio::task::JoinSet::new();
    for listener in listeners {
        let (ends, room) = (Arc::clone(&ends), Arc::clone(&room));
        accepting.spawn(async move {
            let listener = match tokio::net::TcpListener::from_std(listener) {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::warn!(%error, "a device's port can't be carried here");
                    return;
                }
            };
            // Dropped with this, which ends every connection's SSH.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok(permit) = Arc::clone(&room).acquire_owned().await else {
                    return;
                };
                match listener.accept().await {
                    Ok((client, _)) => {
                        let ends = Arc::clone(&ends);
                        connections.spawn(async move {
                            connection(client, &ends).await;
                            drop(permit);
                        });
                    }
                    Err(error) => {
                        tracing::debug!(%error, "a connection for a device was not accepted");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                while connections.try_join_next().is_some() {}
            }
        });
    }
    while accepting.join_next().await.is_some() {}
}

/// Carries `client`'s bytes to the device's port and back.
async fn connection(client: TcpStream, ends: &Ends) {
    let host = ends.device.host.clone();
    // Reads files, and the user's SSH configuration the first time.
    let route = tokio::task::spawn_blocking(move || shared_ssh::joining(&host))
        .await
        .unwrap_or_default();
    let mut command = session_ssh(&route);
    let Destination { address, port } = &ends.destination;
    command
        .arg("-W")
        .arg(format!("{address}:{port}"))
        .args(["--", &ends.device.host])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "SSH could not start for a device's port");
            return;
        }
    };
    let (Some(to), Some(from), Some(errors)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return;
    };
    relay(client, to, from, errors, ends).await;
}

/// Carries both directions until the device's side ends. One that ends
/// before it answered a request gets a page that says why.
async fn relay(
    mut client: TcpStream,
    to: impl AsyncWrite + Unpin,
    mut from: impl AsyncRead + Unpin,
    mut errors: impl AsyncRead + Unpin,
    ends: &Ends,
) {
    let _ = client.set_nodelay(true);
    let (mut client_from, mut client_to) = client.split();
    let (asked, request) = (AtomicBool::new(false), Notify::new());
    let given = AtomicU64::new(0);
    let mut said = Vec::new();
    let answered = {
        let up = async {
            let mut to = to;
            let mut buffer = vec![0; 16 * 1024];
            while let Ok(read @ 1..) = client_from.read(&mut buffer).await {
                if !asked.swap(true, Ordering::Relaxed) {
                    request.notify_one();
                }
                if to.write_all(&buffer[..read]).await.is_err() || to.flush().await.is_err() {
                    break;
                }
            }
            // SSH hears that the client is done only once its input closes,
            // which for a child's is when it is dropped. The server may wait
            // for that before it answers.
            let _ = to.shutdown().await;
            drop(to);
            // A client may ask, close its side and read a long answer.
            let mut seen = None;
            while seen != Some(given.load(Ordering::Relaxed)) {
                seen = Some(given.load(Ordering::Relaxed));
                tokio::time::sleep(CLIENT_LEFT).await;
            }
        };
        let heard = async {
            let mut buffer = [0; 1024];
            // Read to the end: SSH would stop at a full pipe.
            while let Ok(read @ 1..) = errors.read(&mut buffer).await {
                said.extend_from_slice(&buffer[..read]);
                if let Some(excess) = said.len().checked_sub(SAID_LIMIT) {
                    said.drain(..excess);
                }
            }
        };
        // Whether the device answered with anything.
        let down = async {
            let mut buffer = vec![0; 16 * 1024];
            let mut any = false;
            loop {
                match from.read(&mut buffer).await {
                    Ok(0) => return any,
                    Ok(read) => {
                        if !any {
                            any = true;
                            ends.answered.notify_waiters();
                        }
                        if client_to.write_all(&buffer[..read]).await.is_err() {
                            return true;
                        }
                        given.fetch_add(read as u64, Ordering::Relaxed);
                    }
                    Err(_) => return true,
                }
            }
        };
        tokio::pin!(up, heard, down);
        let mut heard_all = false;
        let answered = loop {
            tokio::select! {
                answered = &mut down => break answered,
                () = &mut up => return,
                () = &mut heard, if !heard_all => heard_all = true,
            }
        };
        if !answered {
            let settled = async {
                if !heard_all {
                    heard.await;
                }
                request.notified().await;
            };
            tokio::select! {
                () = settled => {}
                () = &mut up => {}
                () = tokio::time::sleep(LAST_WORDS) => {}
            }
        }
        answered
    };
    if !answered && asked.load(Ordering::Relaxed) && ends.plain {
        let page = failure_page(ends, &String::from_utf8_lossy(&said));
        let _ = client_to.write_all(page.as_bytes()).await;
    }
    let _ = client_to.shutdown().await;
    // Closing on bytes the client is still sending resets the connection, and
    // a client may then drop an answer it hasn't read, as macOS does.
    let unread = async {
        let mut buffer = [0; 1024];
        while let Ok(1..) = client_from.read(&mut buffer).await {}
    };
    let _ = tokio::time::timeout(LAST_WORDS, unread).await;
}

/// The page a browser shows where the device's server did not answer.
fn failure_page(ends: &Ends, said: &str) -> String {
    let name = escaped(&ends.device.name);
    let port = ends.destination.port;
    let forwarding = "AllowTcpForwarding in its sshd_config decides that.";
    let (title, next) = if said.contains("administratively prohibited") {
        (
            format!("{name} doesn’t allow this"),
            format!(
                "Its SSH server refuses to forward connections, so port {port} there can’t be opened here. {forwarding}"
            ),
        )
    } else if let Some(reason) = ssh_diagnostics::ssh_reason(said) {
        let next = if network_failure(&reason) {
            format!("Port {port} is on {name}. Reload once it is back.")
        } else {
            escaped(&ssh_diagnostics::ssh_remedy(&reason, &ends.device.host))
        };
        (
            format!("Can’t reach {name}"),
            format!("SSH says: {}. {next}", escaped(&reason)),
        )
    } else if said.contains("connect failed") {
        (
            format!("Nothing answered on port {port} on {name}"),
            format!("Start the server on {name}, then reload."),
        )
    } else if said.contains("orwarding") {
        // The shared connection keeps the reason to itself.
        (
            format!("Nothing answered on port {port} on {name}"),
            format!(
                "Start the server on {name}, then reload. If it is running, {name}’s SSH server may not forward connections: {forwarding}"
            ),
        )
    } else {
        (
            format!("Port {port} on {name} sent nothing back"),
            "The connection closed without an answer. The server there may have stopped, or expect https.".into(),
        )
    };
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"color-scheme\" content=\"light dark\"><title>{title}</title><style>body{{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:20vh auto 0;padding:0 1.5rem}}h1{{font-size:1.25rem;font-weight:600}}</style><h1>{title}</h1><p>{next}</p>"
    );
    format!(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn escaped(text: &str) -> String {
    text.chars().fold(String::new(), |mut out, character| {
        match character {
            '&' | '<' | '>' | '"' | '\'' => {
                let _ = write!(out, "&#{};", u32::from(character));
            }
            _ => out.push(character),
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn ends() -> Ends {
        Ends {
            device: Device {
                name: "build <host>".into(),
                host: "build-host".into(),
                ..serde_json::from_str(r#"{"name":"b","host":"b"}"#).unwrap()
            },
            destination: Destination {
                address: "localhost".into(),
                port: 5173,
            },
            plain: true,
            answered: Notify::new(),
        }
    }

    /// A port free a moment ago, so most likely still.
    fn free_port() -> u16 {
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        free.local_addr().unwrap().port()
    }

    fn login(port: u16) -> Url {
        url(&format!(
            "https://accounts.example.test/auth?client_id=a&redirect_uri=http%3A%2F%2Flocalhost%3A{port}%2Fcallback&state=b"
        ))
    }

    #[test]
    fn only_web_links_to_a_loopback_lead_to_the_device() {
        for (link, address, port) in [
            ("http://localhost:5173/app", "localhost", 5173),
            ("http://api.localhost:3000", "localhost", 3000),
            ("https://localhost", "localhost", 443),
            ("http://0.0.0.0:8000", "localhost", 8000),
            ("http://[::]:8000", "localhost", 8000),
            ("http://127.0.0.1:8080", "localhost", 8080),
            ("http://127.0.1.1:8080", "127.0.1.1", 8080),
            ("http://[::1]:8080", "localhost", 8080),
        ] {
            assert_eq!(
                Destination::of(&url(link)),
                Some(Destination {
                    address: address.into(),
                    port
                }),
                "{link}"
            );
        }
        for link in [
            "https://example.test",
            "http://localhost.example.test",
            "http://192.168.1.4:3000",
            "file:///home/project",
            "ssh://localhost",
        ] {
            assert!(!is_loopback(&url(link)), "{link}");
        }
    }

    #[test]
    fn a_port_in_use_here_is_carried_on_another() {
        let device = ends().device;
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let there = taken.local_addr().unwrap().port();
        let link = url(&format!("http://127.0.0.1:{there}/a?b=c#d"));
        let opened = open(&device, &link).unwrap();
        let here = opened.url.port().unwrap();
        assert_ne!(here, there);
        assert_eq!(opened.moved, Some((there, here)));
        assert_eq!(
            opened.url.as_str(),
            format!("http://127.0.0.1:{here}/a?b=c#d")
        );
        assert!(opened.carry.is_some());

        let again = open(&device, &link).unwrap();
        assert_eq!(again.url, opened.url);
        assert!(again.carry.is_none(), "one listener carries every link");
        let named = open(&device, &url(&format!("http://localhost:{there}/"))).unwrap();
        assert_eq!(named.url.as_str(), format!("http://localhost:{here}/"));
        assert!(named.carry.is_none(), "by either name");
    }

    /// What a browser here shows is saved as the device writes it, so it
    /// means the same in a window whose ports here differ.
    #[test]
    fn an_address_shown_here_is_written_as_the_devices() {
        let device = ends().device;
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let there = taken.local_addr().unwrap().port();
        let mut carried = Vec::new();
        for link in [
            format!("http://localhost:{there}/a?b=1#c"),
            format!("http://127.0.1.1:{there}/a"),
            format!("http://app.localhost:{there}/a"),
        ] {
            let link = url(&link);
            let opened = open(&device, &link).unwrap();
            assert_ne!(opened.url.port(), Some(there));
            assert_eq!(written(&device, &opened.url), link);
            carried.extend(opened.carry);
        }
        assert_eq!(carried.len(), 2, "one for each address there");
        for other in ["https://example.test/a", "about:blank"] {
            assert_eq!(written(&device, &url(other)), url(other));
        }
        let own = url(&format!("http://localhost:{there}/a"));
        assert_eq!(written(&device, &own), own, "nothing here stands on it");
    }

    /// A browser that went to an address as it was given is sent on only
    /// where that didn't lead to the device.
    #[test]
    fn an_address_leads_there_as_given_only_where_that_is_listened_on() {
        let device = ends().device;
        // Free a moment ago, so most likely still.
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let there = free.local_addr().unwrap().port();
        drop(free);
        let before = Instant::now();
        let any = url(&format!("http://0.0.0.0:{there}/"));
        let first = open_shown(&device, &any).unwrap();
        assert!(first.carry.is_some());
        assert!(first.since >= before);
        assert_eq!(first.led, first.moved.is_none());
        let again = open_shown(&device, &any).unwrap();
        assert_eq!((again.led, again.since), (first.led, first.since));
        let other = open_shown(&device, &url(&format!("http://127.0.1.1:{there}/"))).unwrap();
        assert!(!other.led, "nothing listens on that address here");
    }

    /// The address bar shows the port here. Opened from there again, it still
    /// means the device's own port, not the one of that number.
    #[test]
    fn a_port_that_stands_for_the_devices_is_not_carried_again() {
        let device = ends().device;
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let there = taken.local_addr().unwrap().port();
        let link = url(&format!("http://localhost:{there}/a"));
        assert_eq!(carried(&device, &link), None, "nothing is opened");
        let first = open_shown(&device, &link).unwrap();
        let here = first.url.port().unwrap();
        assert_eq!(carried(&device, &link), Some(first.url.clone()));
        assert_eq!(carried(&device, &first.url), Some(first.url.clone()));
        let web = url("https://example.test/a");
        assert_eq!(carried(&device, &web), Some(web));
        assert_eq!(first.moved, Some((there, here)));
        assert!(first.carry.is_some());

        for shown in ["localhost", "127.0.0.1"] {
            let shown = url(&format!("http://{shown}:{here}/b"));
            let again = open_shown(&device, &shown).unwrap();
            assert_eq!(again.url, shown);
            assert_eq!(again.moved, None);
            assert!(again.carry.is_none());
        }
        let typed = open_shown(&device, &link).unwrap();
        assert_eq!(
            typed.url, first.url,
            "the device's own port still leads there"
        );
        assert!(typed.carry.is_none());

        // On another device the number is its own port.
        let other = Device {
            host: "other-host".into(),
            ..device
        };
        let elsewhere = open_shown(&other, &first.url).unwrap();
        assert!(elsewhere.carry.is_some());
    }

    /// Development servers often listen on every address. Taking the loopback
    /// one from under them would send their visitors to the device.
    #[test]
    fn a_server_on_every_address_here_moves_the_link() {
        let mut everywhere = vec![TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap()];
        // Without IPv6 here there is only the first.
        everywhere.extend(TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)));
        for server in everywhere {
            let port = server.local_addr().unwrap().port();
            let (here, _listeners) = listen(port).unwrap();
            assert_ne!(here, port, "{server:?}");
        }
    }

    #[test]
    fn only_a_sign_in_that_returns_to_a_program_there_opens_a_port() {
        for (returned, port) in [
            ("http://localhost:8085/", 8085),
            ("http%3A%2F%2Flocalhost%3A8085%2Fcallback%3Fa%3Db", 8085),
            ("http%3a%2f%2f127.0.0.1%3a40123", 40123),
            ("http://[::1]:1455/auth", 1455),
            ("http%3A%2F%2F%5B%3A%3A1%5D%3A1455%2Fauth", 1455),
        ] {
            let link = format!("https://accounts.example.test/o?a=b&redirect_uri={returned}&c=d");
            let (there, plain) = Destination::returned_to(&url(&link)).expect(returned);
            assert_eq!(there.address, "localhost", "{returned}");
            assert_eq!((there.port, plain), (port, true), "{returned}");
        }
        for link in [
            "https://accounts.example.test/o",
            "https://accounts.example.test/o?redirect_uri=https%3A%2F%2Fexample.test%3A8085",
            "https://accounts.example.test/o?redirect_uri=http://localhost.example.test:8085",
            "https://accounts.example.test/o?redirect_uri=http://192.168.1.4:8085",
            "https://accounts.example.test/o?redirect_uri=http://127.0.1.1:8085",
            "https://accounts.example.test/o?redirect_uri=urn:ietf:wg:oauth:2.0:oob",
            "https://accounts.example.test/o?redirect_uri=http://localhost",
            "https://accounts.example.test/o?redirect_uri=http://localhost:1",
            "https://accounts.example.test/o?next=http://localhost:8085",
            "https://accounts.example.test/o#redirect_uri=http://localhost:8085",
            "file:///o?redirect_uri=http://localhost:8085",
        ] {
            assert!(Destination::returned_to(&url(link)).is_none(), "{link}");
        }
    }

    /// The browser comes back to the port the program named, so another one
    /// here would only hide that it can't.
    #[test]
    fn a_sign_in_opens_its_own_port_or_none() {
        let device = ends().device;
        let mut servers = vec![TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()];
        // Without IPv6 here there is only the first.
        servers.extend(TcpListener::bind((Ipv6Addr::LOCALHOST, 0)));
        for server in &servers {
            let port = server.local_addr().unwrap().port();
            let refused = open_login(&device, &login(port)).err().expect("taken");
            assert_eq!(refused.port, port);
            assert_eq!(refused.error.kind(), io::ErrorKind::AddrInUse, "{server:?}");
        }
        // Nor does the port that stands here for the one there help.
        let there = servers[0].local_addr().unwrap().port();
        let moved = open(&device, &url(&format!("http://localhost:{there}/"))).unwrap();
        assert!(moved.moved.is_some());
        assert!(open_login(&device, &login(there)).is_err());
    }

    #[test]
    fn a_sign_ins_port_is_its_own_until_the_person_opens_it_as_a_link() {
        let device = ends().device;
        let port = free_port();
        let first = open_login(&device, &login(port)).unwrap().unwrap();
        assert_eq!(first.port, port);
        let shown = url(&format!("http://localhost:{port}/"));
        assert_eq!(carried(&device, &shown), None, "not for a page's history");
        let again = open_login(&device, &login(port)).unwrap().unwrap();
        assert!(again.carry.is_none(), "one listener carries every press");
        assert!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_err(),
            "listening before the page opens"
        );
        drop(first);
        let after = open_login(&device, &login(port)).unwrap().unwrap();
        assert!(after.carry.is_some(), "one that ended leaves nothing");

        let opened = open(&device, &shown).unwrap();
        assert_eq!(opened.moved, None, "the window's own listener has it");
        assert!(opened.carry.is_none());
        let kept = open_login(&device, &login(port)).unwrap();
        assert!(kept.is_none(), "it leads there already");
        drop(after);
        assert!(carried(&device, &shown).is_some());
    }

    /// The port closes once the browser came back, or after a while without
    /// it, counted from the last press.
    #[tokio::test(start_paused = true)]
    async fn a_sign_ins_port_closes_once_it_is_done() {
        const MINUTE: Duration = Duration::from_secs(60);
        let started = |host: &str| {
            let there = Destination {
                address: "localhost".into(),
                port: 8085,
            };
            Turn::take(&mut lock_logins(), (host.into(), there))
        };
        let open = |turn: &Turn| lock_logins().contains_key(&turn.key);

        let answered = Notify::new();
        let mut turn = started("never-back");
        let start = tokio::time::Instant::now();
        turn.over(&answered).await;
        assert_eq!(start.elapsed().as_secs(), LOGIN_LIMIT.as_secs());
        assert!(!open(&turn));

        let mut turn = started("back");
        let start = tokio::time::Instant::now();
        tokio::join!(turn.over(&answered), async {
            tokio::time::sleep(MINUTE).await;
            answered.notify_waiters();
        });
        let done = MINUTE + LOGIN_DONE;
        assert_eq!(start.elapsed().as_secs(), done.as_secs());
        assert!(!open(&turn));

        let mut turn = started("pressed-again");
        let key = turn.key.clone();
        let start = tokio::time::Instant::now();
        tokio::join!(turn.over(&answered), async {
            tokio::time::sleep(MINUTE).await;
            let mut logins = lock_logins();
            let login = logins.get_mut(&key).unwrap();
            login.renewed = true;
            login.pressed.notify_one();
        });
        let limit = MINUTE + LOGIN_LIMIT;
        assert_eq!(start.elapsed().as_secs(), limit.as_secs());

        // Opened as a link meanwhile, it is the window's.
        let mut turn = started("kept");
        let login = lock_logins().remove(&turn.key).unwrap();
        login.pressed.notify_one();
        let over = tokio::time::timeout(LOGIN_LIMIT * 2, turn.over(&answered));
        assert!(over.await.is_err(), "it goes on");
    }

    #[tokio::test]
    async fn only_an_answer_from_there_counts_as_one() {
        for (says, counts) in [(&b"HTTP/1.1 200 OK\r\n\r\n"[..], true), (&b""[..], false)] {
            let ends = ends();
            let heard = ends.answered.notified();
            tokio::pin!(heard);
            heard.as_mut().enable();
            answer_from(&ends, says, b"").await;
            let heard = tokio::time::timeout(Duration::ZERO, heard).await;
            assert_eq!(heard.is_ok(), counts);
        }
    }

    async fn answer(device_says: &[u8], ssh_says: &[u8]) -> String {
        answer_from(&ends(), device_says, ssh_says).await
    }

    async fn answer_from(ends: &Ends, device_says: &[u8], ssh_says: &[u8]) -> String {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).await.unwrap();
            answer
        });
        let (accepted, _) = listener.accept().await.unwrap();
        relay(accepted, tokio::io::sink(), device_says, ssh_says, ends).await;
        client.await.unwrap()
    }

    #[tokio::test]
    async fn what_the_server_says_crosses_unchanged() {
        assert_eq!(
            answer(b"HTTP/1.1 200 OK\r\n\r\nhi", b"").await,
            "HTTP/1.1 200 OK\r\n\r\nhi"
        );
    }

    #[tokio::test]
    async fn a_server_that_is_not_there_is_named_on_the_page() {
        for (said, title) in [
            (
                "channel 0: open failed: connect failed: Connection refused\r\nstdio forwarding failed\r\n",
                "Nothing answered on port 5173 on build &#60;host&#62;",
            ),
            (
                "channel 0: open failed: administratively prohibited: open failed\r\n",
                "build &#60;host&#62; doesn’t allow this",
            ),
            (
                "mux_client_request_stdio_fwd: Stdio forwarding request failed: Session open refused by peer\r\n",
                "Nothing answered on port 5173 on build &#60;host&#62;",
            ),
            ("", "Port 5173 on build &#60;host&#62; sent nothing back"),
            (
                "ssh: connect to host build-host port 22: No route to host\r\n",
                "Can’t reach build &#60;host&#62;",
            ),
            (
                "me@build-host: Permission denied (publickey).\r\n",
                "Can’t reach build &#60;host&#62;",
            ),
        ] {
            let page = answer(b"", said.as_bytes()).await;
            assert!(page.starts_with("HTTP/1.1 502 "), "{page}");
            assert!(page.contains(&format!("<h1>{title}</h1>")), "{page}");
        }
    }

    /// `cat` answers only what it is sent, and ends only once its input
    /// closes, as SSH does for a server that waits for the client.
    #[tokio::test]
    async fn a_client_that_is_done_ends_the_connection() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            client.write_all(b"hello").await.unwrap();
            client.shutdown().await.unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).await.unwrap();
            answer
        });
        let (accepted, _) = listener.accept().await.unwrap();
        let mut child = tokio::process::Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (to, from, errors) = (
            child.stdin.take().unwrap(),
            child.stdout.take().unwrap(),
            child.stderr.take().unwrap(),
        );
        let ends = ends();
        let relayed = relay(accepted, to, from, errors, &ends);
        tokio::time::timeout(Duration::from_secs(60), relayed)
            .await
            .expect("the child ended with the client");
        assert_eq!(client.await.unwrap(), "hello");
    }
    /// A client may close its side once it has asked, as `nc -N` does, and
    /// read an answer that takes longer than one with nothing to say may.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_is_done_still_gets_a_long_answer() {
        const PARTS: usize = 4;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            client.write_all(b"hello").await.unwrap();
            client.shutdown().await.unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).await.unwrap();
            answer
        });
        let (accepted, _) = listener.accept().await.unwrap();
        let (to, mut asked) = tokio::io::duplex(1024);
        let (mut answers, from) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let mut question = String::new();
            asked.read_to_string(&mut question).await.unwrap();
            for _ in 0..PARTS {
                tokio::time::sleep(CLIENT_LEFT * 2 / 3).await;
                answers.write_all(question.as_bytes()).await.unwrap();
            }
        });
        relay(accepted, to, from, tokio::io::empty(), &ends()).await;
        server.await.unwrap();
        assert_eq!(client.await.unwrap(), "hello".repeat(PARTS));
    }
}
