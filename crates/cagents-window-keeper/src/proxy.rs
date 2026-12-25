//! The compositor on one side, the programs that draw the window on the other.
//!
//! Every object a program creates has one of its own at the compositor, and messages pass
//! with their identifiers changed. Three things are different from a cable:
//!
//! - The window (its surface and what makes it a window) belongs to the keeper. The program
//!   that has it is its *owner*; [`Proxy::show`] gives it to another.
//! - A program that comes while there is a window is *hidden*: it's told the window's size and
//!   state and draws, but what concerns its window waits in a queue, and of its pictures only
//!   the newest is kept. Its popups are real already, only empty.
//! - Pointers, keyboards, clipboards and input methods stay as they are when the owner
//!   changes. The new one takes them over and is told where they stand.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    io::{self, Write},
    os::{
        fd::{OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

use crate::{
    clipboard::Sources,
    devices::{Device, made_device},
    protocol::{Arg, Interface as I, Shape, event as ev, request as rq},
    sync,
    wire::{FIRST_SERVER_ID, Message, Socket, invalid},
};

/// The display is object 1 for everybody; the registry is the keeper's first own object.
const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
/// wl_surface 7 wants an answer for every commit, those of skipped pictures too.
const NEWEST_COMPOSITOR: u32 = 6;
/// How often a hidden program is asked for its next picture.
pub(crate) const PACE: Duration = Duration::from_millis(16);
/// Beyond this much unread by one side, the other isn't listened to.
const FULL: usize = 16 << 20;
/// How much of what a program says is heard before everybody else has their turn.
const AT_ONCE: usize = 4096;
/// A hidden program that has said more than this about its window does something wrong.
const MOST_WAITING: usize = 1 << 18;

/// An object at the compositor.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Up {
    pub face: I,
    pub version: u32,
    /// The program and its object this one is for.
    pub to: Option<(u32, u32)>,
    /// Destroyed; the number isn't free yet.
    pub dead: bool,
    born: u64,
}

/// An object of a program.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Down {
    pub face: I,
    pub version: u32,
    /// None: only the program knows of it so far.
    pub up: Option<u32>,
    dead: bool,
    /// Bound from the registry: what is asked of it doesn't depend on what was asked before.
    global: bool,
}

/// The window, whoever draws it now. Numbers are the compositor's.
#[derive(Debug)]
pub(crate) struct Window {
    pub surface: u32,
    xdg: u32,
    top: u32,
    base: u32,
    configure: Option<Vec<u32>>,
    bounds: Option<Vec<u32>>,
    capabilities: Option<Vec<u32>>,
    /// Configures not acknowledged yet, and the newest of all.
    pending: VecDeque<u32>,
    serial: Option<u32>,
    fractional_scale: Option<u32>,
    buffer_scale: Option<u32>,
    buffer_transform: Option<u32>,
    decoration: Option<u32>,
    /// The outputs it's on, by their global's name.
    outputs: BTreeSet<u32>,
    /// The picture it shows, with its age: the number may be another object's by now.
    buffer: Option<(u32, u64)>,
}

impl Window {
    fn new(surface: u32, xdg: u32, top: u32, base: u32) -> Self {
        Self {
            surface,
            xdg,
            top,
            base,
            configure: None,
            bounds: None,
            capabilities: None,
            pending: VecDeque::new(),
            serial: None,
            fractional_scale: None,
            buffer_scale: None,
            buffer_transform: None,
            decoration: None,
            outputs: BTreeSet::new(),
            buffer: None,
        }
    }
}

/// A window as a hidden program has set it up. Numbers are the program's.
#[derive(Clone, Copy, Debug)]
struct Sketch {
    surface: u32,
    xdg: u32,
    top: u32,
    configured: bool,
    /// The configure its last picture answers, and the one its next one will.
    acknowledged: Option<u32>,
    acknowledging: Option<u32>,
}

type Point = [u32; 3];

/// What a surface of a hidden program would show.
#[derive(Debug, Default)]
struct Held {
    born: u64,
    /// It's no window: it may exist at the compositor.
    settled: bool,
    commits: u32,
    /// The newest picture, and the callbacks for it.
    buffer: u32,
    committed: [Option<Point>; 2],
    waiting: Vec<u32>,
    /// What was said for the next one.
    attached: Option<u32>,
    points: [Option<Point>; 2],
    asked: Vec<u32>,
}

pub(crate) struct Client {
    pub socket: Socket,
    pub objects: HashMap<u32, Down>,
    registries: Vec<u32>,
    /// Numbers in the server's range that are free again, and the next new one.
    spare: Vec<u32>,
    fresh: u32,
    hidden: bool,
    /// It says when it closes its window. If it only takes it away, it's falling apart.
    says_when: bool,
    window: Option<Sketch>,
    queue: Vec<Message>,
    /// What `queue` speaks of.
    referenced: Referenced,
    held: HashMap<u32, Held>,
    /// Its surfaces by the xdg surface, sync surface, scale and decoration made for them.
    surfaces: HashMap<u32, u32>,
    timelines: HashMap<u32, OwnedFd>,
    keymaps: HashMap<u32, u64>,
}

pub struct Proxy {
    pub(crate) up: Socket,
    pub(crate) ups: HashMap<u32, Up>,
    spare: Vec<u32>,
    fresh: u32,
    born: u64,
    globals: BTreeMap<u32, (I, u32)>,
    pub(crate) clients: BTreeMap<u32, Client>,
    next_client: u32,
    pub(crate) owner: Option<u32>,
    /// The last owner that has gone.
    last: Option<u32>,
    pub(crate) window: Option<Window>,
    /// What the last owner left at the compositor.
    left: Vec<u32>,
    /// Seats and outputs by their global's name.
    seats: HashMap<u32, u32>,
    outputs: HashMap<u32, u32>,
    pub(crate) devices: HashMap<u32, Device>,
    pub(crate) offers: HashMap<u32, Vec<String>>,
    pub(crate) sources: Sources,
    /// Surfaces by the xdg surface, sync surface and scale made for them, toplevels by the
    /// decoration.
    about: HashMap<u32, u32>,
    /// The base each xdg surface was made by.
    bases: HashMap<u32, u32>,
    pings: HashMap<u32, u32>,
    holding: bool,
    kept: Vec<Message>,
    /// Not everything that was said has been heard.
    more: bool,
    start: Instant,
    paced: Instant,
}

impl Proxy {
    pub fn new(compositor: UnixStream) -> io::Result<Self> {
        let own = |face, version| Up {
            face,
            version,
            to: None,
            dead: false,
            born: 0,
        };
        let mut proxy = Self {
            up: Socket::new(compositor)?,
            ups: HashMap::from([
                (DISPLAY, own(I::WlDisplay, 1)),
                (REGISTRY, own(I::WlRegistry, 1)),
            ]),
            spare: Vec::new(),
            fresh: REGISTRY + 1,
            born: 0,
            globals: BTreeMap::new(),
            clients: BTreeMap::new(),
            next_client: 1,
            owner: None,
            last: None,
            window: None,
            left: Vec::new(),
            seats: HashMap::new(),
            outputs: HashMap::new(),
            devices: HashMap::new(),
            offers: HashMap::new(),
            sources: Sources::default(),
            about: HashMap::new(),
            bases: HashMap::new(),
            pings: HashMap::new(),
            holding: false,
            kept: Vec::new(),
            more: false,
            start: Instant::now(),
            paced: Instant::now(),
        };
        proxy
            .up
            .send(Message::new(DISPLAY, rq::wl_display::get_registry).word(REGISTRY));
        Ok(proxy)
    }

    /// Lets a program in. While there is an owner or a window, it's hidden.
    pub fn add(&mut self, stream: UnixStream) -> io::Result<u32> {
        let id = self.next_client;
        let display = Down {
            face: I::WlDisplay,
            version: 1,
            up: Some(DISPLAY),
            dead: false,
            global: true,
        };
        let hidden = self.owner.is_some() || self.window.is_some();
        self.clients.insert(
            id,
            Client {
                socket: Socket::new(stream)?,
                objects: HashMap::from([(DISPLAY, display)]),
                registries: Vec::new(),
                spare: Vec::new(),
                fresh: FIRST_SERVER_ID,
                hidden,
                says_when: false,
                window: None,
                queue: Vec::new(),
                referenced: Referenced::default(),
                held: HashMap::new(),
                surfaces: HashMap::new(),
                timelines: HashMap::new(),
                keymaps: HashMap::new(),
            },
        );
        self.next_client += 1;
        if !hidden {
            self.owner = Some(id);
        }
        Ok(id)
    }

    /// Whether the window is on the screen.
    pub fn stands(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window.buffer.is_some())
    }

    /// How many pictures of its window a hidden program has drawn.
    pub fn pictures(&self, client: u32) -> u32 {
        let Some(client) = self.clients.get(&client) else {
            return 0;
        };
        client
            .window
            .and_then(|window| client.held.get(&window.surface))
            .filter(|held| held.buffer != 0)
            .map_or(0, |held| held.commits)
    }

    /// A program says that it will say when it closes its window, or that it does so now.
    /// Until then the window stays, whatever becomes of the program.
    pub fn says_when(&mut self, id: u32, closing: bool) {
        if let Some(client) = self.clients.get_mut(&id) {
            client.says_when = !closing;
        }
        // It may have left already, with nobody after it.
        let its = self.owner.or(self.last) == Some(id);
        if closing
            && its
            && let Err(error) = self.drop_orphan()
        {
            log(format_args!("{error}"));
        }
    }

    /// The owner, if it has taken its window away without a word and is still there.
    pub fn falls_apart(&self) -> Option<u32> {
        let top = self.window.as_ref()?.top;
        let orphan = self.ups.get(&top).is_some_and(|up| up.to.is_none());
        self.owner.filter(|_| orphan)
    }

    /// What the owner has taken away of its window without a word goes after all, and all
    /// that was around it if the owner has left.
    fn drop_orphan(&mut self) -> io::Result<()> {
        let Some(window) = &self.window else {
            return Ok(());
        };
        let (its, top) = ([window.surface, window.xdg, window.top], window.top);
        let nobodys = self.owner.is_none();
        let goes = |up: &u32| {
            its.contains(up)
                || self.about.get(up) == Some(&top)
                || nobodys && !self.sources.serves(*up)
        };
        let (go, stay) = std::mem::take(&mut self.left).into_iter().partition(goes);
        self.left = stay;
        self.tear_down(go);
        if self.ups.get(&top).is_some_and(|top| top.to.is_some()) {
            return Ok(());
        }
        self.window = None;
        // Keys that waited for the next owner are this one's after all.
        if self.holding {
            Ok(())
        } else {
            self.let_through()
        }
    }

    /// From now on keys, presses and the like wait for the next owner.
    pub fn hold(&mut self) {
        self.holding = true;
    }

    /// Gives what waited to the owner there is.
    pub fn let_through(&mut self) -> io::Result<()> {
        self.holding = false;
        for message in std::mem::take(&mut self.kept) {
            self.deliver(message)?;
        }
        Ok(())
    }

    /// Whether nothing is under way that a new owner couldn't take up: a button or finger
    /// down, a drag, a word being composed, a copy only half fetched.
    pub fn quiet(&self) -> bool {
        self.devices.values().all(Device::quiet) && !self.sources.busy()
    }

    // ---- both ways ----

    /// Descriptors to wait for, with whether to read and to write.
    pub fn waits_for(&self, waits: &mut Vec<(RawFd, bool, bool)>) {
        waits.push((
            self.up.as_raw_fd(),
            !self.owner_full(),
            self.up.backlog() > 0,
        ));
        let up_full = self.up.backlog() > FULL;
        for client in self.clients.values() {
            let socket = &client.socket;
            waits.push((socket.as_raw_fd(), !up_full, socket.backlog() > 0));
        }
        waits.extend(self.sources.waits_for());
    }

    fn owner_full(&self) -> bool {
        self.owner
            .and_then(|owner| self.clients.get(&owner))
            .is_some_and(|client| client.socket.backlog() > FULL)
    }

    /// Whether there is more to hear that nothing announces any more.
    pub fn has_more(&self) -> bool {
        self.more
    }

    /// Whether a hidden program waits to be asked for its next picture.
    pub fn paces(&self) -> bool {
        self.clients
            .values()
            .any(|client| client.held.values().any(|held| !held.waiting.is_empty()))
    }

    /// Passes on all that is there. Returns the programs that have left; an error means that
    /// the compositor has.
    pub fn turn(&mut self) -> io::Result<Vec<u32>> {
        self.sources.turn();
        while !self.owner_full() {
            let ups = &self.ups;
            let message = self.up.next(|object, opcode| {
                Ok(ups.get(&object).map_or(0, |up| {
                    count_fds(up.face.describe().events.get(usize::from(opcode)))
                }))
            })?;
            match message {
                Some(message) => self.event(message)?,
                None => break,
            }
        }
        let mut gone = Vec::new();
        self.more = false;
        for id in self.clients.keys().copied().collect::<Vec<_>>() {
            if let Err(error) = self.hear(id) {
                log(format_args!("program {id}: {error}"));
                gone.push(id);
            } else if self.clients[&id].socket.ended() {
                gone.push(id);
            }
        }
        if self.paced.elapsed() >= PACE {
            self.paced = Instant::now();
            self.pace();
        }
        for (id, client) in &mut self.clients {
            if !gone.contains(id) && client.socket.flush().is_err() {
                gone.push(*id);
            }
        }
        self.up.flush()?;
        if self.up.ended() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the compositor closed the connection",
            ));
        }
        for &id in &gone {
            self.leave(id);
        }
        Ok(gone)
    }

    fn hear(&mut self, id: u32) -> io::Result<()> {
        for heard in 0.. {
            if self.up.backlog() > FULL {
                break;
            }
            if heard == AT_ONCE {
                self.more = true;
                break;
            }
            let Some(client) = self.clients.get_mut(&id) else {
                return Ok(());
            };
            let objects = &client.objects;
            let message = client.socket.next(|object, opcode| {
                let down = objects
                    .get(&object)
                    .ok_or_else(|| invalid(format!("no object {object}")))?;
                let shape = down.face.describe().requests.get(usize::from(opcode));
                Ok(count_fds(Some(shape.ok_or_else(|| {
                    invalid(format!("{:?} has no request {opcode}", down.face))
                })?)))
            })?;
            match message {
                Some(message) => self.request(id, message)?,
                None => return Ok(()),
            }
        }
        Ok(())
    }

    /// Answers the pictures a hidden program has shown nobody, so that it draws the next one.
    fn pace(&mut self) {
        let time = self.start.elapsed().as_millis() as u32;
        for client in self.clients.values_mut() {
            let due: Vec<u32> = client
                .held
                .values_mut()
                .flat_map(|held| held.waiting.drain(..))
                .collect();
            for callback in due {
                client.end(Message::new(callback, ev::wl_callback::done).word(time));
            }
        }
    }

    /// A program has gone. What the owner had stays, so that the window stands.
    pub fn leave(&mut self, id: u32) {
        let Some(client) = self.clients.remove(&id) else {
            return;
        };
        let mut objects = Vec::new();
        for up in client.objects.values().filter_map(|down| down.up) {
            if let Some(object) = self.ups.get_mut(&up).filter(|_| up != DISPLAY) {
                object.to = None;
                if !object.dead {
                    objects.push(up);
                }
            }
        }
        if self.owner == Some(id) {
            self.owner = None;
            self.last = Some(id);
            self.left.append(&mut objects);
            self.sources.abandoned(!client.socket.ended());
            for (serial, base) in std::mem::take(&mut self.pings) {
                self.up
                    .send(Message::new(base, rq::xdg_wm_base::pong).word(serial));
            }
        } else {
            self.tear_down(objects);
        }
    }

    // ---- from a program ----

    fn request(&mut self, id: u32, message: Message) -> io::Result<()> {
        let client = &self.clients[&id];
        let down = client.objects[&message.object];
        if down.dead {
            return Err(invalid(format!("{:?} was destroyed", down.face)));
        }
        match (down.face, message.opcode) {
            (I::WlDisplay, rq::wl_display::get_registry) => {
                let registry = *message
                    .words
                    .first()
                    .ok_or_else(|| invalid("no registry"))?;
                let globals = self
                    .globals
                    .iter()
                    .map(|(n, g)| (*n, *g))
                    .collect::<Vec<_>>();
                let client = self.clients.get_mut(&id).expect("it spoke");
                client.know(registry, I::WlRegistry, 1);
                client.registries.push(registry);
                for (name, (face, version)) in globals {
                    client.socket.send(global(registry, name, face, version));
                }
                Ok(())
            }
            (I::WlRegistry, _) => self.bind(id, &message),
            _ if self.clients[&id].hidden => self.hide(id, message),
            _ => self.speak(id, message),
        }
    }

    fn bind(&mut self, id: u32, message: &Message) -> io::Result<()> {
        let shape = &I::WlRegistry.describe().requests[usize::from(rq::wl_registry::bind)];
        let at = message
            .places(shape)
            .ok_or_else(|| invalid("a bind that can't be read"))?[1]
            .1;
        let (name, version, object) = (message.words[0], message.words[at - 1], message.words[at]);
        let client = self.clients.get_mut(&id).expect("it spoke");
        let Some(&(face, newest)) = self.globals.get(&name) else {
            // Taken away as the program asked for it.
            let named = message.read_text(1).as_deref().and_then(I::named);
            client.know(object, named.unwrap_or(I::WlRegistry), version);
            return Ok(());
        };
        client.know(object, face, version);
        client.objects.get_mut(&object).expect("just made").global = true;
        // The window is made from these two, and a later program may know a newer version.
        let asked = match face {
            I::WlCompositor | I::XdgWmBase => newest,
            _ => version,
        };
        let up = self.create(face, asked, Some((id, object)));
        self.clients
            .get_mut(&id)
            .and_then(|client| client.objects.get_mut(&object))
            .expect("just made")
            .up = Some(up);
        self.up.send(
            Message::new(REGISTRY, rq::wl_registry::bind)
                .word(name)
                .text(face.describe().name)
                .word(asked)
                .word(up),
        );
        match face {
            I::WlSeat => {
                self.seats.insert(up, name);
            }
            I::WlOutput => {
                self.outputs.insert(up, name);
                self.tell_outputs(id, Some(object));
            }
            _ => {}
        }
        Ok(())
    }

    fn create(&mut self, face: I, version: u32, to: Option<(u32, u32)>) -> u32 {
        let id = self.spare.pop().unwrap_or_else(|| {
            self.fresh += 1;
            self.fresh - 1
        });
        self.born += 1;
        self.ups.insert(
            id,
            Up {
                face,
                version,
                to,
                dead: false,
                born: self.born,
            },
        );
        id
    }

    /// The compositor's number for an object of a program.
    pub(crate) fn up_of(&self, client: u32, object: u32) -> Option<u32> {
        self.clients
            .get(&client)?
            .objects
            .get(&object)?
            .up
            .filter(|up| !self.ups[up].dead)
    }

    /// Passes a request on, as the same said with other numbers.
    pub(crate) fn pass(&mut self, id: u32, message: Message) -> io::Result<()> {
        self.pass_with(id, message, None)
    }

    /// As `pass`; `stands_for` is an object the program names, and what to say instead.
    fn pass_with(
        &mut self,
        id: u32,
        mut message: Message,
        stands_for: Option<(u32, u32)>,
    ) -> io::Result<()> {
        let object = message.object;
        let down = self.clients[&id].objects[&object];
        let shape = &down.face.describe().requests[usize::from(message.opcode)];
        let places = message
            .places(shape)
            .ok_or_else(|| invalid(format!("{:?}.{} can't be read", down.face, shape.name)))?;
        let mut target = self.up_of(id, object);
        for &(arg, at) in &places {
            let word = message.words.get(at).copied().unwrap_or_default();
            if matches!(arg, Arg::Object(_)) && word != 0 {
                match stands_for.filter(|(from, _)| *from == word) {
                    Some((_, to)) => message.words[at] = to,
                    None => match self.up_of(id, word) {
                        Some(up) => message.words[at] = up,
                        None => target = None,
                    },
                }
            }
        }
        let version = target.map_or(0, |up| self.ups[&up].version);
        for (arg, at) in places {
            let Arg::New(Some(face)) = arg else { continue };
            let new = message.words[at];
            let up = target.map(|_| self.create(face, version, Some((id, new))));
            let client = self.clients.get_mut(&id).expect("it spoke");
            client.know(new, face, down.version);
            client.objects.get_mut(&new).expect("just made").up = up;
            message.words[at] = up.unwrap_or_default();
        }
        let client = self.clients.get_mut(&id).expect("it spoke");
        if shape.ends {
            if object >= FIRST_SERVER_ID {
                client.objects.remove(&object);
                client.spare.push(object);
            } else if down.up.is_none() {
                client.end_object(object);
            } else {
                client.objects.get_mut(&object).expect("it spoke").dead = true;
            }
        }
        // What concerns something the compositor doesn't know concerns nobody.
        if let Some(target) = target {
            message.object = target;
            if shape.ends {
                self.bury(target);
            }
            self.up.send(message);
        }
        Ok(())
    }

    /// The compositor's object is destroyed; its number is free when the compositor says so.
    fn bury(&mut self, up: u32) {
        if let Some(object) = self.ups.get_mut(&up) {
            object.dead = true;
            self.devices.remove(&up);
            self.sources.forget(up);
            if self.offers.remove(&up).is_some() {
                self.devices.values_mut().for_each(|d| d.forget(up));
            }
            self.about.remove(&up);
            self.bases.remove(&up);
            self.seats.remove(&up);
            self.outputs.remove(&up);
        }
    }

    /// A request of a program that isn't hidden: noted where it concerns the window or a
    /// device, and passed on.
    fn speak(&mut self, id: u32, mut message: Message) -> io::Result<()> {
        let object = message.object;
        let face = self.clients[&id].objects[&object].face;
        let up = self.up_of(id, object);
        let words = message.words.clone();
        let word = |at: usize| words.get(at).copied().unwrap_or_default();
        if self.keeps_window_from(id, face, up, message.opcode) {
            let up = up.expect("it's of the window");
            self.ups.get_mut(&up).expect("it stands").to = None;
            self.left.push(up);
            let client = self.clients.get_mut(&id).expect("it spoke");
            client.end_object(object);
            return Ok(());
        }
        match (face, message.opcode) {
            (I::WlSurface, rq::wl_surface::attach) => {
                let version = self.clients[&id].objects[&object].version;
                let newer = up.is_some_and(|up| self.ups[&up].version >= 5);
                if version < 5 && newer && (word(1), word(2)) != (0, 0) {
                    // The surface is newer than the program thinks and wants this said apart.
                    message.words[1..].fill(0);
                    let offset = Message::new(object, rq::wl_surface::offset);
                    self.pass(id, offset.word(word(1)).word(word(2)))?;
                }
                let buffer = self.up_of(id, word(0)).map(|up| (up, self.ups[&up].born));
                if let Some(window) = self.window.as_mut().filter(|w| Some(w.surface) == up) {
                    window.buffer = buffer;
                }
            }
            (I::XdgSurface, rq::xdg_surface::ack_configure) => {
                if let Some(window) = self.window.as_mut().filter(|w| Some(w.xdg) == up) {
                    // The owner before may have acknowledged this one or a later one.
                    let Some(at) = window.pending.iter().position(|serial| *serial == word(0))
                    else {
                        return Ok(());
                    };
                    window.pending.drain(..=at);
                }
            }
            // It has thought better of it: a new window instead of the one it took away.
            (I::XdgSurface, rq::xdg_surface::get_toplevel) if self.falls_apart().is_some() => {
                self.drop_orphan()?;
            }
            // A window with a picture can't get a new one of these.
            (
                I::ZxdgDecorationManagerV1,
                rq::zxdg_decoration_manager_v1::get_toplevel_decoration,
            ) => {
                if let Some(kept) = self.kept_decoration(self.up_of(id, word(1))) {
                    return self.decorate_again(id, &message, kept);
                }
            }
            (I::XdgToplevel, rq::xdg_toplevel::destroy)
                if self.window.as_ref().is_some_and(|w| Some(w.top) == up) =>
            {
                self.window = None;
            }
            (I::XdgWmBase, rq::xdg_wm_base::pong) => {
                if let Some(base) = self.pings.remove(&word(0)) {
                    message.object = base;
                    self.up.send(message);
                    return Ok(());
                }
            }
            _ => self.note_device_request(id, face, up, &message),
        }
        let opcode = message.opcode;
        self.pass(id, message)?;
        self.note_new_device(id, face, (object, opcode, &words));
        match (face, words.first().and_then(|new| self.up_of(id, *new))) {
            (I::XdgWmBase, Some(xdg)) if self.ups[&xdg].face == I::XdgSurface => {
                if let (Some(base), Some(surface)) = (up, self.up_of(id, word(1))) {
                    self.about.insert(xdg, surface);
                    self.bases.insert(xdg, base);
                }
            }
            (I::XdgSurface, Some(top))
                if self.window.is_none() && self.ups[&top].face == I::XdgToplevel =>
            {
                let xdg = up.expect("it made a toplevel");
                if let (Some(&surface), Some(&base)) = (self.about.get(&xdg), self.bases.get(&xdg))
                {
                    self.window = Some(Window::new(surface, xdg, top, base));
                }
            }
            (
                I::WpFractionalScaleManagerV1
                | I::ZxdgDecorationManagerV1
                | I::WpLinuxDrmSyncobjManagerV1,
                Some(new),
            ) => {
                if let Some(of) = self.up_of(id, word(1)) {
                    self.about.insert(new, of);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether a program is about to take the window away without having said that it closes
    /// it, as one does that falls apart. The next one gets it then.
    fn keeps_window_from(&self, id: u32, face: I, up: Option<u32>, opcode: u16) -> bool {
        let (Some(up), Some(window)) = (up, &self.window) else {
            return false;
        };
        self.clients[&id].says_when
            && face.describe().requests[usize::from(opcode)].ends
            && ([window.surface, window.xdg, window.top].contains(&up)
                || face == I::ZxdgToplevelDecorationV1 && self.about.get(&up) == Some(&window.top))
    }

    /// The decoration of a toplevel that was taken away without a word.
    fn kept_decoration(&self, top: Option<u32>) -> Option<u32> {
        let top = top?;
        let mut left = self.left.iter().copied();
        left.find(|up| self.about.get(up) == Some(&top))
    }

    /// The owner asks for the decoration it has taken away.
    fn decorate_again(&mut self, id: u32, message: &Message, kept: u32) -> io::Result<()> {
        let decoration = message.words[0];
        let version = self.clients[&id].objects[&message.object].version;
        let client = self.clients.get_mut(&id).expect("it spoke");
        client.know(decoration, I::ZxdgToplevelDecorationV1, version);
        self.link(id, decoration, kept);
        // It hasn't said yet what it prefers this time.
        self.up.send(Message::new(
            kept,
            rq::zxdg_toplevel_decoration_v1::unset_mode,
        ));
        if let Some(mode) = self.window.as_ref().and_then(|window| window.decoration) {
            let configure = ev::zxdg_toplevel_decoration_v1::configure;
            self.say(id, Message::new(decoration, configure).word(mode));
        }
        Ok(())
    }

    // ---- from a hidden program ----

    fn hide(&mut self, id: u32, message: Message) -> io::Result<()> {
        let object = message.object;
        let client = self.clients.get_mut(&id).expect("it spoke");
        let face = client.objects[&object].face;
        let word = |at: usize| message.words.get(at).copied().unwrap_or_default();
        let window = client.window;
        match (face, message.opcode) {
            (I::WlCompositor, rq::wl_compositor::create_surface) => {
                self.born += 1;
                let held = Held {
                    born: self.born,
                    ..Held::default()
                };
                client.held.insert(word(0), held);
            }
            (I::WlSurface, rq::wl_surface::attach) => {
                client.held.entry(object).or_default().attached = Some(word(0));
                return Ok(());
            }
            (
                I::WlSurface,
                rq::wl_surface::damage | rq::wl_surface::damage_buffer | rq::wl_surface::offset,
            ) => return Ok(()),
            (I::WlSurface, rq::wl_surface::frame) => {
                client.know(word(0), I::WlCallback, 1);
                client.held.entry(object).or_default().asked.push(word(0));
                return Ok(());
            }
            (I::WlSurface, rq::wl_surface::commit) => return self.hidden_commit(id, message),
            (I::WlSurface, rq::wl_surface::destroy)
            | (I::XdgSurface, rq::xdg_surface::destroy)
            | (I::XdgToplevel, rq::xdg_toplevel::destroy)
                if window.is_some_and(|w| [w.surface, w.xdg, w.top].contains(&object)) =>
            {
                return Err(invalid("it took its window back"));
            }
            (I::WlSurface, rq::wl_surface::destroy) => {
                client.held.remove(&object);
            }
            (
                I::WpLinuxDrmSyncobjSurfaceV1,
                point @ (rq::wp_linux_drm_syncobj_surface_v1::set_acquire_point
                | rq::wp_linux_drm_syncobj_surface_v1::set_release_point),
            ) => {
                if let Some(held) = client
                    .surfaces
                    .get(&object)
                    .and_then(|surface| client.held.get_mut(surface))
                {
                    let release = point == rq::wp_linux_drm_syncobj_surface_v1::set_release_point;
                    held.points[usize::from(release)] = Some([word(0), word(1), word(2)]);
                }
                return Ok(());
            }
            (
                I::WpLinuxDrmSyncobjManagerV1,
                rq::wp_linux_drm_syncobj_manager_v1::import_timeline,
            ) => {
                if let Some(fd) = message.fds.first() {
                    client.timelines.insert(word(0), fd.try_clone()?);
                }
            }
            (I::WpLinuxDrmSyncobjTimelineV1, rq::wp_linux_drm_syncobj_timeline_v1::destroy) => {
                client.timelines.remove(&object);
                client.lose_picture(|held| {
                    held.committed
                        .iter()
                        .flatten()
                        .any(|point| point[0] == object)
                });
            }
            (I::WlBuffer, rq::wl_buffer::destroy) => {
                client.lose_picture(|held| held.buffer == object);
            }
            (I::WpFifoV1, rq::wp_fifo_v1::set_barrier | rq::wp_fifo_v1::wait_barrier)
            | (I::WpCommitTimerV1, rq::wp_commit_timer_v1::set_timestamp) => return Ok(()),
            (I::WpPresentation, rq::wp_presentation::feedback) => {
                client.know(word(1), I::WpPresentationFeedback, 1);
                client.end(Message::new(
                    word(1),
                    ev::wp_presentation_feedback::discarded,
                ));
                return Ok(());
            }
            (I::XdgWmBase, rq::xdg_wm_base::get_xdg_surface)
            | (I::WpLinuxDrmSyncobjManagerV1, rq::wp_linux_drm_syncobj_manager_v1::get_surface) => {
                client.surfaces.insert(word(0), word(1));
            }
            (I::XdgSurface, rq::xdg_surface::get_toplevel) if window.is_none() => {
                if let Some(&surface) = client.surfaces.get(&object) {
                    client.window = Some(Sketch {
                        surface,
                        xdg: object,
                        top: word(0),
                        configured: false,
                        acknowledged: None,
                        acknowledging: None,
                    });
                }
            }
            (I::XdgSurface, rq::xdg_surface::get_popup) => {
                if let Some(&surface) = client.surfaces.get(&object) {
                    self.settle(id, surface)?;
                }
                // Its popup can be there before it has the window: both are the same one.
                if let (Some(sketch), Some(window)) = (window, &self.window)
                    && sketch.xdg == word(1)
                {
                    let xdg = window.xdg;
                    return self.pass_with(id, message, Some((sketch.xdg, xdg)));
                }
            }
            (I::WlSubcompositor, rq::wl_subcompositor::get_subsurface) => {
                self.settle(id, word(1))?;
            }
            (I::XdgSurface, rq::xdg_surface::ack_configure)
                if window.is_some_and(|window| window.xdg == object) =>
            {
                client.window.as_mut().expect("just seen").acknowledging = Some(word(0));
                return Ok(());
            }
            (
                I::XdgToplevel,
                rq::xdg_toplevel::set_maximized
                | rq::xdg_toplevel::unset_maximized
                | rq::xdg_toplevel::set_fullscreen
                | rq::xdg_toplevel::unset_fullscreen
                | rq::xdg_toplevel::set_minimized
                | rq::xdg_toplevel::r#move
                | rq::xdg_toplevel::resize
                | rq::xdg_toplevel::show_window_menu,
            ) if window.is_some_and(|window| window.top == object) => {
                // The window is already as the person has it.
                return Ok(());
            }
            (I::ZwpLinuxDmabufV1, rq::zwp_linux_dmabuf_v1::get_surface_feedback) => {
                // What suits the window suits whoever draws it next.
                if let Some(window) = &self.window
                    && self.up_of(id, word(1)).is_none()
                {
                    let (from, to) = (word(1), window.surface);
                    return self.pass_with(id, message, Some((from, to)));
                }
            }
            (
                I::WpFractionalScaleManagerV1,
                rq::wp_fractional_scale_manager_v1::get_fractional_scale,
            ) => {
                let (scale, surface) = (word(0), word(1));
                client.surfaces.insert(scale, surface);
                self.defer(id, message)?;
                self.tell_scale(id, scale);
                return Ok(());
            }
            (
                I::ZxdgDecorationManagerV1,
                rq::zxdg_decoration_manager_v1::get_toplevel_decoration,
            ) => {
                let (decoration, top) = (word(0), word(1));
                self.defer(id, message)?;
                if let Some(mode) = self.window.as_ref().and_then(|window| window.decoration)
                    && window.is_some_and(|window| window.top == top)
                {
                    let configure = ev::zxdg_toplevel_decoration_v1::configure;
                    self.say(id, Message::new(decoration, configure).word(mode));
                }
                return Ok(());
            }
            (I::WlSeat, rq::wl_seat::get_keyboard) => {
                let (keyboard, seat) = (word(0), object);
                self.defer(id, message)?;
                self.tell_keymap(id, keyboard, seat);
                return Ok(());
            }
            _ => {}
        }
        if self.waits(id, &message, &self.clients[&id].referenced)? {
            self.defer(id, message)
        } else {
            self.speak(id, message)
        }
    }

    /// A surface turned out to be no window: it and what waited for that become real.
    fn settle(&mut self, id: u32, surface: u32) -> io::Result<()> {
        let client = self.clients.get_mut(&id).expect("it spoke");
        match client.held.get_mut(&surface) {
            Some(held) if !held.settled => held.settled = true,
            _ => return Ok(()),
        }
        client.referenced = Referenced::default();
        for message in std::mem::take(&mut client.queue) {
            if self.waits(id, &message, &self.clients[&id].referenced)? {
                self.clients.get_mut(&id).expect("it spoke").keep(message);
            } else {
                self.speak(id, message)?;
            }
        }
        Ok(())
    }

    /// Whether a hidden program's request has to wait until it has the window.
    fn waits(&self, id: u32, message: &Message, earlier: &Referenced) -> io::Result<bool> {
        let client = &self.clients[&id];
        let Down { face, global, .. } = client.objects[&message.object];
        let shape = &face.describe().requests[usize::from(message.opcode)];
        let places = message
            .places(shape)
            .ok_or_else(|| invalid(format!("{face:?}.{} can't be read", shape.name)))?;
        Ok(match (face, message.opcode) {
            (I::WlCompositor, rq::wl_compositor::create_surface) => !client
                .held
                .get(&message.words[0])
                .is_some_and(|h| h.settled),
            // Taken over from the owner, or told too early where the pointer is.
            (I::ZwpTabletManagerV2, rq::zwp_tablet_manager_v2::get_tablet_seat) => true,
            (face, opcode) if made_device(face, opcode, 0, 0).is_some() => true,
            _ => {
                self.up_of(id, message.object).is_none()
                    || earlier.arguments.contains(&message.object)
                    || (shape.ends || !global) && earlier.targets.contains(&message.object)
                    || places.iter().any(|&(arg, at)| {
                        matches!(arg, Arg::Object(_))
                            && message.words[at] != 0
                            && self.up_of(id, message.words[at]).is_none()
                    })
            }
        })
    }

    fn defer(&mut self, id: u32, message: Message) -> io::Result<()> {
        let client = self.clients.get_mut(&id).expect("it spoke");
        let down = client.objects[&message.object];
        let shape = &down.face.describe().requests[usize::from(message.opcode)];
        let places = message
            .places(shape)
            .ok_or_else(|| invalid(format!("{:?}.{} can't be read", down.face, shape.name)))?;
        for (arg, at) in places {
            if let Arg::New(Some(face)) = arg {
                client.know(message.words[at], face, down.version);
            }
        }
        if client.queue.len() == MOST_WAITING {
            return Err(invalid("it never stops talking about its window"));
        }
        client.keep(message);
        Ok(())
    }

    fn hidden_commit(&mut self, id: u32, message: Message) -> io::Result<()> {
        let object = message.object;
        let client = self.clients.get_mut(&id).expect("it spoke");
        if let Some(window) = client.window.as_mut().filter(|w| w.surface == object) {
            window.acknowledged = window.acknowledging.take().or(window.acknowledged);
        }
        let held = client.held.entry(object).or_default();
        held.commits += 1;
        let asked = std::mem::take(&mut held.asked);
        held.waiting.extend(asked);
        let mut skipped = None;
        if let Some(buffer) = held.attached.take() {
            let before = std::mem::replace(&mut held.buffer, buffer);
            let points = std::mem::take(&mut held.points);
            let committed = std::mem::replace(&mut held.committed, points);
            skipped = Some((before, committed, buffer));
        }
        let empty = held.buffer == 0;
        if let Some((before, committed, buffer)) = skipped {
            client.release(before, committed, buffer);
        }
        if !empty {
            return Ok(());
        }
        if let Some(window) = &mut client.window
            && window.surface == object
        {
            if !std::mem::replace(&mut window.configured, true) {
                self.sketch_out(id, true);
            }
            return Ok(());
        }
        // A popup asks for its place this way.
        if self.up_of(id, object).is_some() {
            return self.speak(id, message);
        }
        Ok(())
    }

    /// Tells a hidden program the window's size and state as the compositor last gave them.
    fn sketch_out(&mut self, id: u32, first: bool) {
        let (Some(window), Some(client)) = (&self.window, self.clients.get(&id)) else {
            return;
        };
        let Some(sketch) = client.window.filter(|sketch| sketch.configured) else {
            return;
        };
        let (Some(configure), Some(serial)) = (&window.configure, window.serial) else {
            return;
        };
        let mut say = Vec::new();
        if first {
            let scales = [
                (ev::wl_surface::preferred_buffer_scale, window.buffer_scale),
                (
                    ev::wl_surface::preferred_buffer_transform,
                    window.buffer_transform,
                ),
            ];
            for (event, value) in scales {
                say.extend(value.map(|value| Message::new(sketch.surface, event).word(value)));
            }
            let limits = [
                (ev::xdg_toplevel::configure_bounds, &window.bounds),
                (ev::xdg_toplevel::wm_capabilities, &window.capabilities),
            ];
            for (event, words) in limits {
                say.extend(
                    words
                        .as_ref()
                        .map(|words| Message::new(sketch.top, event).words(words)),
                );
            }
        }
        say.push(Message::new(sketch.top, ev::xdg_toplevel::configure).words(configure));
        say.push(Message::new(sketch.xdg, ev::xdg_surface::configure).word(serial));
        if first {
            self.tell_outputs(id, None);
            // Its object may be older than the window.
            self.tell_hidden_scale();
        }
        for message in say {
            self.say(id, message);
        }
    }

    /// Tells a program that its window is on the outputs it is on, or on one it just bound.
    fn tell_outputs(&mut self, id: u32, only: Option<u32>) {
        let (Some(window), Some(client)) = (&self.window, self.clients.get(&id)) else {
            return;
        };
        let surface = match client.window {
            Some(sketch) if sketch.configured => sketch.surface,
            Some(_) => return,
            None => match self.ups.get(&window.surface).and_then(|up| up.to) {
                Some((owner, surface)) if owner == id => surface,
                _ => return,
            },
        };
        let outputs: Vec<u32> = client
            .objects
            .iter()
            .filter(|(object, _)| only.is_none_or(|only| only == **object))
            .filter(|(_, down)| {
                let name = down.up.and_then(|up| self.outputs.get(&up));
                name.is_some_and(|name| window.outputs.contains(name))
            })
            .map(|(object, _)| *object)
            .collect();
        for output in outputs {
            self.say(
                id,
                Message::new(surface, ev::wl_surface::enter).word(output),
            );
        }
    }

    fn tell_scale(&mut self, id: u32, scale: u32) {
        let client = &self.clients[&id];
        let surface = client.surfaces.get(&scale).copied();
        if let Some(value) = self.window.as_ref().and_then(|w| w.fractional_scale)
            && surface.is_some()
            && client.window.map(|sketch| sketch.surface) == surface
        {
            let preferred = ev::wp_fractional_scale_v1::preferred_scale;
            self.say(id, Message::new(scale, preferred).word(value));
        }
    }

    /// A keymap takes a while to read, so a hidden program has it before it needs it.
    fn tell_keymap(&mut self, id: u32, keyboard: u32, seat: u32) {
        let version = self.clients[&id].objects[&seat].version;
        let Some(name) = self.seat_name(id, seat) else {
            return;
        };
        let found = self.devices.iter().find(|(up, device)| {
            device.seat == name
                && self.ups[up].face == I::WlKeyboard
                && self.ups[up].version == version
        });
        if let Some((_, device)) = found {
            let (say, generation) = (device.keymap(keyboard), device.generation);
            for message in say {
                self.say(id, message);
            }
            self.clients
                .get_mut(&id)
                .expect("it spoke")
                .keymaps
                .insert(keyboard, generation);
        }
    }

    pub(crate) fn seat_name(&self, id: u32, seat: u32) -> Option<u32> {
        self.seats.get(&self.up_of(id, seat)?).copied()
    }

    // ---- the window changes hands ----

    /// Gives the window to a hidden program. What it has drawn last is what's seen next. An
    /// error means that nothing here can be relied on any more.
    pub fn show(&mut self, id: u32) -> io::Result<Duration> {
        let begun = Instant::now();
        let client = self.clients.get_mut(&id);
        let Some(sketch) = client.and_then(|client| client.window.take()) else {
            return Err(invalid("a program without a window can't have this one"));
        };
        if let Some(owner) = self.owner {
            self.leave(owner);
        }
        let Some(window) = &mut self.window else {
            return Err(invalid("there is no window to hand on"));
        };
        self.owner = Some(id);
        let client = self.clients.get_mut(&id).expect("it has a window");
        client.hidden = false;
        client.referenced = Referenced::default();
        let queue = std::mem::take(&mut client.queue);
        let mut held: Vec<(u32, Held)> = client.held.drain().collect();
        client.surfaces.clear();
        client.timelines.clear();

        // First everything the last owner had goes, except what is taken over.
        let mut stay = HashSet::from([window.surface, window.xdg, window.top, window.base]);
        let is = |(up, born): &(u32, u64)| self.ups.get(up).is_some_and(|up| up.born == *born);
        let before = window.buffer.take().filter(is).map(|(up, _)| up);
        stay.extend(before);
        // A window with a picture can't get a decoration, only keep its own.
        let decorations = self.about.iter().filter(|(_, of)| **of == window.top);
        stay.extend(decorations.map(|(up, _)| *up));
        for up in &self.left {
            let selected = self.devices.get(up).and_then(|device| device.selection);
            if self.devices.contains_key(up) || self.sources.serves(*up) {
                stay.insert(*up);
            }
            stay.extend(selected);
        }
        let plain = [
            Message::new(window.surface, rq::wl_surface::set_opaque_region).word(0),
            Message::new(window.surface, rq::wl_surface::set_input_region).word(0),
            Message::new(window.surface, rq::wl_surface::set_buffer_transform).word(0),
            Message::new(window.surface, rq::wl_surface::set_buffer_scale).word(1),
            Message::new(window.top, rq::xdg_toplevel::set_max_size).words(&[0, 0]),
            Message::new(window.top, rq::xdg_toplevel::set_min_size).words(&[0, 0]),
        ];
        let mut pending = window.pending.iter();
        let known = pending.position(|serial| Some(*serial) == sketch.acknowledged);
        let acknowledge = known
            .and_then(|at| window.pending.drain(..=at).next_back())
            .map(|serial| Message::new(window.xdg, rq::xdg_surface::ack_configure).word(serial));
        let left = std::mem::take(&mut self.left);
        let (stay, go): (Vec<u32>, Vec<u32>) = left.into_iter().partition(|up| stay.contains(up));
        self.left = stay;
        self.tear_down(go);
        for message in plain.into_iter().chain(acknowledge) {
            self.up.send(message);
        }

        // Then the new one's requests, in their order.
        let mut taken = Vec::new();
        for message in queue {
            match self.take_over(id, &message, sketch) {
                Taken::Over(up) => taken.push((up, message.words[0])),
                Taken::ForNothing => {}
                Taken::No => self.speak(id, message)?,
            }
        }
        for (up, object) in taken {
            let known = self
                .clients
                .get_mut(&id)
                .and_then(|client| client.keymaps.remove(&object));
            self.introduce(up, known)?;
        }
        let mut rest = std::mem::take(&mut self.left);
        rest.retain(|up| {
            // What another program has copied is the new one's to paste since it was told.
            let free = self.ups.get(up).is_some_and(|object| object.to.is_none());
            free && Some(*up) != before && !self.stays(*up)
        });
        self.tear_down(rest);

        // Then its pictures; the window's last, which shows them all at once.
        held.sort_by_key(|(surface, held)| {
            let last = *surface == sketch.surface;
            (last, std::cmp::Reverse(held.born))
        });
        for (surface, held) in held {
            self.draw(id, surface, held)?;
        }
        if let Some(serial) = sketch.acknowledging {
            let acknowledge = Message::new(sketch.xdg, rq::xdg_surface::ack_configure);
            self.speak(id, acknowledge.word(serial))?;
        }
        if self.stands() {
            self.tear_down(before.into_iter().collect());
        } else {
            self.left.extend(before);
        }
        self.let_through()?;
        Ok(begun.elapsed())
    }

    /// What outlives an owner without being anybody's: the base the window came from and a
    /// clipboard the keeper answers for.
    fn stays(&self, up: u32) -> bool {
        self.sources.serves(up) || self.window.as_ref().is_some_and(|window| window.base == up)
    }

    /// Makes the object a request of the new owner creates stand for what is already there.
    fn take_over(&mut self, id: u32, message: &Message, sketch: Sketch) -> Taken {
        let down = self.clients[&id].objects[&message.object];
        let word = |at: usize| message.words.get(at).copied().unwrap_or_default();
        let (new, second) = (word(0), word(1));
        let Some(window) = &self.window else {
            return Taken::No;
        };
        let up = if let Some((face, seat)) =
            made_device(down.face, message.opcode, message.object, second)
        {
            let name = self.seat_name(id, seat);
            let left = self.left.iter().copied().filter(|up| {
                let object = &self.ups[up];
                object.face == face
                    && object.version == down.version
                    && self.devices.get(up).is_some_and(|d| Some(d.seat) == name)
            });
            left.min_by_key(|up| self.ups[up].born)
        } else {
            match (down.face, message.opcode) {
                (I::WlCompositor, rq::wl_compositor::create_surface) if new == sketch.surface => {
                    Some(window.surface)
                }
                (I::XdgWmBase, rq::xdg_wm_base::get_xdg_surface) if new == sketch.xdg => {
                    Some(window.xdg)
                }
                (I::XdgSurface, rq::xdg_surface::get_toplevel) if new == sketch.top => {
                    Some(window.top)
                }
                (
                    I::ZxdgDecorationManagerV1,
                    rq::zxdg_decoration_manager_v1::get_toplevel_decoration,
                ) if second == sketch.top => {
                    let its = self.kept_decoration(Some(window.top));
                    if its.is_none() {
                        // The one before had none, and it's too late to ask for one.
                        return Taken::ForNothing;
                    }
                    its
                }
                _ => None,
            }
        };
        let Some(up) = up else {
            return Taken::No;
        };
        self.link(id, new, up);
        self.renew(up);
        Taken::Over(up)
    }

    fn link(&mut self, id: u32, object: u32, up: u32) {
        self.ups.get_mut(&up).expect("it stands").to = Some((id, object));
        let client = self.clients.get_mut(&id).expect("it has the window");
        client.objects.get_mut(&object).expect("it waits").up = Some(up);
        self.left.retain(|left| *left != up);
    }

    /// Shows the newest picture of a surface that was hidden.
    fn draw(&mut self, id: u32, surface: u32, held: Held) -> io::Result<()> {
        let empty = held.buffer == 0;
        if !empty || !held.waiting.is_empty() || !held.settled && held.commits > 0 {
            let buffer = (!empty).then_some(held.buffer);
            self.draw_with(id, surface, held.committed, buffer, held.waiting)?;
            self.speak(id, Message::new(surface, rq::wl_surface::commit))?;
        }
        // The rest of the next one is still to come.
        self.draw_with(id, surface, held.points, held.attached, held.asked)
    }

    fn draw_with(
        &mut self,
        id: u32,
        surface: u32,
        points: [Option<Point>; 2],
        buffer: Option<u32>,
        callbacks: Vec<u32>,
    ) -> io::Result<()> {
        if let Some(sync) = self.sync_surface(id, surface) {
            let set = [
                rq::wp_linux_drm_syncobj_surface_v1::set_acquire_point,
                rq::wp_linux_drm_syncobj_surface_v1::set_release_point,
            ];
            for (request, point) in set.into_iter().zip(points) {
                if let Some(point) = point {
                    self.speak(id, Message::new(sync, request).words(&point))?;
                }
            }
        }
        if let Some(buffer) = buffer {
            let attach = Message::new(surface, rq::wl_surface::attach);
            self.speak(id, attach.words(&[buffer, 0, 0]))?;
            let up = self.up_of(id, surface).and_then(|up| self.ups.get(&up));
            let damage = if up.is_some_and(|up| up.version >= 4) {
                rq::wl_surface::damage_buffer
            } else {
                rq::wl_surface::damage
            };
            let all = i32::MAX as u32;
            self.speak(id, Message::new(surface, damage).words(&[0, 0, all, all]))?;
        }
        for callback in callbacks {
            let frame = Message::new(surface, rq::wl_surface::frame);
            self.speak(id, frame.word(callback))?;
        }
        Ok(())
    }

    fn sync_surface(&self, id: u32, surface: u32) -> Option<u32> {
        let surface = self.up_of(id, surface)?;
        let mut objects = self.clients.get(&id)?.objects.iter();
        objects
            .find(|(_, down)| {
                down.face == I::WpLinuxDrmSyncobjSurfaceV1
                    && down.up.and_then(|up| self.about.get(&up)) == Some(&surface)
            })
            .map(|(object, _)| *object)
    }

    /// Destroys objects nobody has any more, the newest first.
    pub(crate) fn tear_down(&mut self, mut objects: Vec<u32>) {
        objects.retain(|up| self.ups.get(up).is_some_and(|object| !object.dead));
        objects.sort_by_key(|up| std::cmp::Reverse(self.ups[up].born));
        for up in objects {
            let object = self.ups[&up];
            // The devices taken over came from these.
            if matches!(
                object.face,
                I::WlSeat
                    | I::WlDataDeviceManager
                    | I::XdgWmBase
                    | I::ZwpPrimarySelectionDeviceManagerV1
                    | I::ZwpTextInputManagerV3
            ) {
                continue;
            }
            let end = object.face.describe().requests.iter().position(|request| {
                request.ends && request.args.is_empty() && request.since <= object.version
            });
            if let Some(opcode) = end {
                self.up.send(Message::new(up, opcode as u16));
                self.bury(up);
            }
        }
    }

    // ---- from the compositor ----

    fn event(&mut self, message: Message) -> io::Result<()> {
        let Some(up) = self.ups.get(&message.object).copied() else {
            return Ok(());
        };
        let Some(shape) = up.face.describe().events.get(usize::from(message.opcode)) else {
            return Err(invalid(format!(
                "{:?} has no event {}",
                up.face, message.opcode
            )));
        };
        let places = message
            .places(shape)
            .ok_or_else(|| invalid(format!("{:?}.{} can't be read", up.face, shape.name)))?;
        for (arg, at) in places {
            if let Arg::New(Some(face)) = arg {
                self.born += 1;
                self.ups.insert(
                    message.words[at],
                    Up {
                        face,
                        version: up.version,
                        to: None,
                        dead: up.dead,
                        born: self.born,
                    },
                );
            }
        }
        match (up.face, message.opcode) {
            (I::WlDisplay, ev::wl_display::delete_id) => {
                self.deleted(message.words[0]);
                Ok(())
            }
            (I::WlDisplay, _) => {
                let (object, code) = (message.words[0], message.words[1]);
                let what = message.read_text(2).unwrap_or_default();
                let face = self.ups.get(&object).map(|up| up.face);
                Err(io::Error::other(format!(
                    "the compositor refused {face:?} ({code}): {what}"
                )))
            }
            (I::WlRegistry, ev::wl_registry::global) => {
                let (name, version) = (message.words[0], *message.words.last().unwrap_or(&1));
                if let Some(face) = message.read_text(1).as_deref().and_then(I::named) {
                    let known = match face {
                        I::WlCompositor => NEWEST_COMPOSITOR,
                        _ => face.describe().version,
                    };
                    let version = version.min(known);
                    self.globals.insert(name, (face, version));
                    for client in self.clients.values_mut() {
                        for registry in client.registries.clone() {
                            client.socket.send(global(registry, name, face, version));
                        }
                    }
                }
                Ok(())
            }
            (I::WlRegistry, _) => {
                let name = message.words[0];
                if self.globals.remove(&name).is_some() {
                    if let Some(window) = &mut self.window {
                        window.outputs.remove(&name);
                    }
                    for client in self.clients.values_mut() {
                        for registry in client.registries.clone() {
                            let gone = Message::new(registry, ev::wl_registry::global_remove);
                            client.socket.send(gone.word(name));
                        }
                    }
                }
                Ok(())
            }
            _ if up.dead => Ok(()),
            // Nobody to tell for the moment: the next owner hears it.
            _ if self.is_input(&up, &message) && (self.holding || self.nobody_draws()) => {
                // Where the pointer went after what is kept of it matters too.
                let kept = |message: &Message| {
                    let face = self.ups.get(&message.object).map(|up| up.face);
                    face == Some(I::WlPointer)
                };
                if !self.nobody_draws() || up.face != I::WlPointer || self.kept.iter().any(kept) {
                    self.kept.push(message);
                } else {
                    // Without a program behind the window a press can only be a mistake.
                    let _ = self.track(&up, &message);
                }
                Ok(())
            }
            _ => self.deliver(message),
        }
    }

    /// There is a window and no program for it, or one that has taken it away already.
    fn nobody_draws(&self) -> bool {
        self.window.is_some() && self.owner.is_none() || self.falls_apart().is_some()
    }

    fn is_input(&self, up: &Up, message: &Message) -> bool {
        match up.face {
            I::WlPointer
            | I::WlKeyboard
            | I::WlTouch
            | I::ZwpTextInputV3
            | I::WlDataDevice
            | I::WlDataOffer
            | I::ZwpPrimarySelectionDeviceV1
            | I::ZwpPrimarySelectionOfferV1 => true,
            I::XdgToplevel => message.opcode == ev::xdg_toplevel::close,
            _ => false,
        }
    }

    fn deleted(&mut self, up: u32) {
        let Some(object) = self.ups.remove(&up) else {
            return;
        };
        self.spare.push(up);
        if let Some((id, object)) = object.to
            && let Some(client) = self.clients.get_mut(&id)
        {
            client.end_object(object);
        }
    }

    fn deliver(&mut self, message: Message) -> io::Result<()> {
        let Some(up) = self.ups.get(&message.object).copied().filter(|up| !up.dead) else {
            return Ok(());
        };
        if !self.track(&up, &message) {
            return Ok(());
        }
        if let Some(window) = self.window.as_mut() {
            let is = |object: u32| message.object == object;
            match (up.face, message.opcode) {
                (I::WlSurface, ev::wl_surface::enter | ev::wl_surface::leave)
                    if is(window.surface) =>
                {
                    let Some(&name) = self.outputs.get(&message.words[0]) else {
                        return Ok(());
                    };
                    let changed = if message.opcode == ev::wl_surface::enter {
                        window.outputs.insert(name)
                    } else {
                        window.outputs.remove(&name)
                    };
                    if changed {
                        self.tell_output(name, message.opcode);
                    }
                    return Ok(());
                }
                (I::WlSurface, ev::wl_surface::preferred_buffer_scale) if is(window.surface) => {
                    window.buffer_scale = message.words.first().copied();
                }
                (I::WlSurface, ev::wl_surface::preferred_buffer_transform) if is(window.surface) => {
                    window.buffer_transform = message.words.first().copied();
                }
                (I::WpFractionalScaleV1, _)
                    if self.about.get(&message.object) == Some(&window.surface) =>
                {
                    window.fractional_scale = message.words.first().copied();
                    self.tell_hidden_scale();
                }
                (I::ZxdgToplevelDecorationV1, _)
                    if self.about.get(&message.object) == Some(&window.top) =>
                {
                    window.decoration = message.words.first().copied();
                }
                (I::XdgToplevel, ev::xdg_toplevel::configure) if is(window.top) => {
                    window.configure = Some(message.words.clone());
                }
                (I::XdgToplevel, ev::xdg_toplevel::configure_bounds) if is(window.top) => {
                    window.bounds = Some(message.words.clone());
                }
                (I::XdgToplevel, ev::xdg_toplevel::wm_capabilities) if is(window.top) => {
                    window.capabilities = Some(message.words.clone());
                }
                (I::XdgSurface, ev::xdg_surface::configure) if is(window.xdg) => {
                    window.serial = Some(message.words[0]);
                    window.pending.push_back(message.words[0]);
                    let hidden: Vec<u32> = self
                        .clients
                        .iter()
                        .filter(|(_, client)| client.hidden)
                        .map(|(id, _)| *id)
                        .collect();
                    for id in hidden {
                        self.sketch_out(id, false);
                    }
                }
                _ => {}
            }
        }
        if up.face == I::XdgWmBase {
            return self.ping(message);
        }
        if up.to.is_none() {
            return self.answer_for_the_last_owner(&up, message);
        }
        self.tell(message)
    }

    /// The window came to an output or left it; each program has the output its own way.
    fn tell_output(&mut self, name: u32, event: u16) {
        for id in self.clients.keys().copied().collect::<Vec<_>>() {
            let client = &self.clients[&id];
            let surface = match client.window {
                Some(sketch) if sketch.configured => sketch.surface,
                Some(_) => continue,
                None => {
                    let window = self.window.as_ref().map(|window| window.surface);
                    match window.and_then(|up| self.ups[&up].to) {
                        Some((owner, surface)) if owner == id => surface,
                        _ => continue,
                    }
                }
            };
            let outputs: Vec<u32> = client
                .objects
                .iter()
                .filter(|(_, down)| down.up.and_then(|up| self.outputs.get(&up)) == Some(&name))
                .map(|(object, _)| *object)
                .collect();
            for output in outputs {
                self.say(id, Message::new(surface, event).word(output));
            }
        }
    }

    fn tell_hidden_scale(&mut self) {
        let scales: Vec<(u32, u32)> = self
            .clients
            .iter()
            .filter(|(_, client)| client.hidden)
            .flat_map(|(id, client)| client.surfaces.keys().map(|object| (*id, *object)))
            .filter(|(id, object)| {
                let down = self.clients[id].objects.get(object);
                down.is_some_and(|down| down.face == I::WpFractionalScaleV1)
            })
            .collect();
        for (id, scale) in scales {
            self.tell_scale(id, scale);
        }
    }

    /// The compositor asks whether the window is alive. That is the owner's to answer; with
    /// none for the moment, a new one is on its way.
    fn ping(&mut self, message: Message) -> io::Result<()> {
        let serial = message.words[0];
        let owner = self.owner.filter(|_| !self.nobody_draws());
        let base = owner.and_then(|owner| {
            let objects = &self.clients.get(&owner)?.objects;
            let base = objects
                .iter()
                .find(|(_, down)| down.face == I::XdgWmBase && !down.dead)?;
            Some((owner, *base.0))
        });
        match base {
            Some((owner, base)) => {
                self.pings.insert(serial, message.object);
                self.say(
                    owner,
                    Message::new(base, ev::xdg_wm_base::ping).word(serial),
                );
            }
            None => self
                .up
                .send(Message::new(message.object, rq::xdg_wm_base::pong).word(serial)),
        }
        Ok(())
    }

    /// Passes an event on to the program whose object it is about.
    pub(crate) fn tell(&mut self, mut message: Message) -> io::Result<()> {
        let up = self.ups[&message.object];
        let Some((id, object)) = up.to else {
            return Ok(());
        };
        let Some(client) = self.clients.get_mut(&id) else {
            return Ok(());
        };
        let Some(down) = client.objects.get(&object).copied().filter(|d| !d.dead) else {
            return Ok(());
        };
        let shape = &up.face.describe().events[usize::from(message.opcode)];
        if shape.since > down.version {
            return Ok(());
        }
        let places = message
            .places(shape)
            .ok_or_else(|| invalid(format!("{:?}.{} can't be read", up.face, shape.name)))?;
        for (arg, at) in places {
            let word = message.words.get(at).copied().unwrap_or_default();
            match arg {
                Arg::Object(_) if word != 0 => {
                    match self.ups.get(&word).and_then(|about| about.to) {
                        Some((owner, about)) if owner == id => message.words[at] = about,
                        // About something this program has nothing to do with.
                        _ => return Ok(()),
                    }
                }
                Arg::New(Some(face)) => {
                    let new = client.spare.pop().unwrap_or_else(|| {
                        client.fresh += 1;
                        client.fresh - 1
                    });
                    client.know(new, face, down.version);
                    client.objects.get_mut(&new).expect("just made").up = Some(word);
                    self.ups.get_mut(&word).expect("just announced").to = Some((id, new));
                    message.words[at] = new;
                }
                _ => {}
            }
        }
        if up.face == I::ZwpTextInputV3 && message.opcode == ev::zwp_text_input_v3::done {
            // Counted by this owner's commits, not by those before.
            let before = self.devices.get(&message.object).map_or(0, |d| d.base);
            message.words[0] = message.words[0].wrapping_sub(before);
        }
        let ended = shape.ends.then_some(message.object);
        message.object = object;
        client.socket.send(message);
        if let Some(object) = ended {
            self.bury(object);
        }
        Ok(())
    }

    /// Tells a program something in its own numbers, if it knows of such a thing.
    pub(crate) fn say(&mut self, id: u32, message: Message) {
        if let Some(client) = self.clients.get_mut(&id)
            && let Some(down) = client.objects.get(&message.object)
            && !down.dead
            && down.face.describe().events[usize::from(message.opcode)].since <= down.version
        {
            client.socket.send(message);
        }
    }
}

impl Client {
    pub(crate) fn know(&mut self, object: u32, face: I, version: u32) {
        self.objects.entry(object).or_insert(Down {
            face,
            version,
            up: None,
            dead: false,
            global: false,
        });
    }

    /// Something said about the window waits until the program has it.
    fn keep(&mut self, message: Message) {
        self.referenced.add(&self.objects, &message);
        self.queue.push(message);
    }

    /// An object only the program knows of has said its last.
    fn end(&mut self, last: Message) {
        let object = last.object;
        self.socket.send(last);
        self.end_object(object);
    }

    fn end_object(&mut self, object: u32) {
        self.objects.remove(&object);
        self.registries.retain(|registry| *registry != object);
        if object < FIRST_SERVER_ID {
            self.socket
                .send(Message::new(DISPLAY, ev::wl_display::delete_id).word(object));
        }
    }

    /// A picture nobody has seen makes room for the next: its buffer is free again.
    fn release(&mut self, buffer: u32, points: [Option<Point>; 2], next: u32) {
        if let Some([timeline, high, low]) = points[1] {
            let point = u64::from(high) << 32 | u64::from(low);
            if let Some(timeline) = self.timelines.get(&timeline)
                && let Err(error) = sync::signal(timeline, point)
            {
                log(format_args!("a skipped picture stays taken: {error}"));
            }
        } else if buffer != 0 && buffer != next && self.objects.contains_key(&buffer) {
            self.socket
                .send(Message::new(buffer, ev::wl_buffer::release));
        }
    }

    fn lose_picture(&mut self, lost: impl Fn(&Held) -> bool) {
        for held in self.held.values_mut().filter(|held| lost(held)) {
            held.buffer = 0;
            held.committed = [None; 2];
        }
    }
}

/// What became of a new owner's request for something that may be there already.
enum Taken {
    Over(u32),
    /// The program goes without.
    ForNothing,
    No,
}

/// Objects that requests still waiting speak of.
#[derive(Default)]
struct Referenced {
    targets: HashSet<u32>,
    arguments: HashSet<u32>,
}

impl Referenced {
    fn add(&mut self, objects: &HashMap<u32, Down>, message: &Message) {
        self.targets.insert(message.object);
        let face = objects[&message.object].face;
        let shape = &face.describe().requests[usize::from(message.opcode)];
        for (arg, at) in message.places(shape).unwrap_or_default() {
            if matches!(arg, Arg::Object(_)) {
                self.arguments.insert(message.words[at]);
            }
        }
    }
}

fn count_fds(shape: Option<&Shape>) -> usize {
    shape.map_or(0, |shape| {
        shape.args.iter().filter(|arg| **arg == Arg::Fd).count()
    })
}

fn global(registry: u32, name: u32, face: I, version: u32) -> Message {
    Message::new(registry, ev::wl_registry::global)
        .word(name)
        .text(face.describe().name)
        .word(version)
}

pub(crate) fn log(what: std::fmt::Arguments<'_>) {
    // Whoever read this may be gone, which is no reason to lose the window.
    let _ = writeln!(io::stderr(), "cagents window keeper: {what}");
}
