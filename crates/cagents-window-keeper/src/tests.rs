//! A compositor and programs that only know the wire, with the keeper between them. All in
//! one thread: nothing happens unless a test says so.

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    thread,
    time::{Duration, Instant},
};

use crate::{
    TO_END, TO_END_ASKED, Until,
    course::Start,
    protocol::{Arg, Interface as I, event as ev, request as rq},
    proxy::{PACE, Proxy},
    there,
    wire::{FIRST_SERVER_ID, Message, Socket},
};

/// Something said to one side.
#[derive(Debug)]
struct Heard {
    object: u32,
    face: I,
    name: &'static str,
    words: Vec<u32>,
    fds: Vec<OwnedFd>,
}

/// One side of a connection, which keeps count of its objects as libwayland does.
struct Side {
    socket: Socket,
    objects: BTreeMap<u32, (I, u32)>,
    /// Whether it hears requests, and gives out numbers from the server's range.
    server: bool,
    fresh: u32,
    /// The highest number the other side may give next.
    next: u32,
}

impl Side {
    fn new(stream: UnixStream, server: bool) -> Self {
        Self {
            socket: Socket::new(stream).unwrap(),
            objects: BTreeMap::from([(1, (I::WlDisplay, 1))]),
            server,
            fresh: if server { FIRST_SERVER_ID } else { 2 },
            next: if server { 2 } else { FIRST_SERVER_ID },
        }
    }

    fn say(&mut self, message: Message) {
        self.socket.send(message);
        self.socket.flush().unwrap();
    }

    fn hear(&mut self) -> Vec<Heard> {
        let mut all = Vec::new();
        loop {
            let (objects, server) = (&self.objects, self.server);
            let shapes = |face: I| {
                if server {
                    face.describe().requests
                } else {
                    face.describe().events
                }
            };
            let message = self.socket.next(|object, opcode| {
                let (face, _) = objects
                    .get(&object)
                    .unwrap_or_else(|| panic!("no object {object}"));
                let args = shapes(*face)[usize::from(opcode)].args;
                Ok(args.iter().filter(|arg| **arg == Arg::Fd).count())
            });
            let Some(message) = message.unwrap() else {
                return all;
            };
            let (face, version) = self.objects[&message.object];
            let shape = match server {
                true => &face.describe().requests[usize::from(message.opcode)],
                false => &face.describe().events[usize::from(message.opcode)],
            };
            assert!(
                shape.since <= version,
                "{face:?}.{} in version {version}",
                shape.name
            );
            for (arg, at) in message.places(shape).expect(shape.name) {
                let word = message.words.get(at).copied().unwrap_or_default();
                match arg {
                    Arg::New(new) => {
                        let (new, version) = match new {
                            Some(new) => (new, version),
                            None => {
                                let name = message.read_text(1).unwrap();
                                (I::named(&name).unwrap(), message.words[at - 1])
                            }
                        };
                        self.expect_new(word);
                        self.objects.insert(word, (new, version));
                    }
                    Arg::Object(Some(kind)) if word != 0 => {
                        let known = self.objects.get(&word).unwrap_or_else(|| {
                            panic!("{face:?}.{} names {word}, which isn't there", shape.name)
                        });
                        assert_eq!(known.0, kind, "{face:?}.{}", shape.name);
                    }
                    _ => {}
                }
            }
            if (face, message.opcode, server) == (I::WlDisplay, ev::wl_display::delete_id, false) {
                self.objects.remove(&message.words[0]);
                continue;
            }
            if shape.ends {
                self.objects.remove(&message.object);
                if server && message.object < FIRST_SERVER_ID {
                    let deleted = Message::new(1, ev::wl_display::delete_id);
                    self.say(deleted.word(message.object));
                }
            }
            all.push(Heard {
                object: message.object,
                face,
                name: shape.name,
                words: message.words,
                fds: message.fds,
            });
        }
    }

    /// libwayland ends a connection whose numbers have gaps or are given twice.
    fn expect_new(&mut self, id: u32) {
        assert!(!self.objects.contains_key(&id), "{id} is there already");
        assert!(id <= self.next, "{id} leaves a gap after {}", self.next);
        assert_eq!(self.server, id < FIRST_SERVER_ID);
        self.next = self.next.max(id + 1);
    }

    fn all(&self, face: I) -> Vec<u32> {
        let found = self.objects.iter().filter(|(_, (known, _))| *known == face);
        found.map(|(id, _)| *id).collect()
    }

    fn the(&self, face: I) -> u32 {
        let all = self.all(face);
        assert_eq!(all.len(), 1, "{face:?}: {all:?}");
        all[0]
    }

    fn create(&mut self, face: I, version: u32) -> u32 {
        self.fresh += 1;
        self.objects.insert(self.fresh - 1, (face, version));
        self.fresh - 1
    }
}

const GLOBALS: [(I, u32); 13] = [
    (I::WlCompositor, 6),
    (I::XdgWmBase, 6),
    (I::WlSeat, 9),
    (I::WlOutput, 4),
    (I::WlShm, 1),
    (I::WlDataDeviceManager, 3),
    (I::ZwpTextInputManagerV3, 1),
    (I::WpFractionalScaleManagerV1, 1),
    (I::ZxdgDecorationManagerV1, 1),
    (I::WlSubcompositor, 1),
    (I::WpPresentation, 1),
    (I::ZwpPrimarySelectionDeviceManagerV1, 1),
    (I::WpViewporter, 1),
];

struct Stage {
    proxy: Proxy,
    screen: Side,
}

/// A program with a window and everything around it.
struct Window {
    id: u32,
    side: Side,
    compositor: u32,
    base: u32,
    seat: u32,
    shm: u32,
    surface: u32,
    xdg: u32,
    top: u32,
    pointer: u32,
    keyboard: u32,
    clipboard: u32,
    input: u32,
    sources: u32,
}

impl Stage {
    fn new() -> Self {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut stage = Self {
            proxy: Proxy::new(ours).unwrap(),
            screen: Side::new(theirs, true),
        };
        stage.turn();
        assert_eq!(stage.heard(), ["wl_display.get_registry"]);
        for (name, (face, version)) in GLOBALS.iter().enumerate() {
            stage
                .screen
                .say(global(2, name as u32 + 1, *face, *version));
        }
        stage.turn();
        stage
    }

    fn turn(&mut self) -> Vec<u32> {
        self.proxy.turn().unwrap()
    }

    /// What the compositor has heard since, by name.
    fn heard(&mut self) -> Vec<String> {
        names(&self.screen.hear())
    }

    fn event(&mut self, message: Message) {
        self.screen.say(message);
        self.turn();
    }

    /// Lets a program in that sets up a window as our toolkit does: devices first.
    fn open(&mut self, compositor_version: u32) -> Window {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let id = self.proxy.add(ours).unwrap();
        let mut side = Side::new(theirs, false);
        let registry = side.create(I::WlRegistry, 1);
        side.say(Message::new(1, rq::wl_display::get_registry).word(registry));
        self.turn();
        let mut bound = HashMap::new();
        for global in side.hear() {
            assert_eq!(global.name, "global");
            let name = Message::new(0, 0)
                .words(&global.words)
                .read_text(1)
                .unwrap();
            let face = I::named(&name).unwrap();
            let newest = *global.words.last().unwrap();
            let version = match face {
                I::WlCompositor => compositor_version,
                _ => newest,
            };
            let object = side.create(face, version);
            let bind = Message::new(registry, rq::wl_registry::bind);
            side.say(
                bind.word(global.words[0])
                    .text(&name)
                    .word(version)
                    .word(object),
            );
            bound.insert(face, object);
        }
        let seat = bound[&I::WlSeat];
        let mut make = |face: I, version: u32, by: I, opcode: u16, more: &[u32]| {
            let object = side.create(face, version);
            side.say(Message::new(bound[&by], opcode).word(object).words(more));
            object
        };
        let pointer = make(I::WlPointer, 9, I::WlSeat, rq::wl_seat::get_pointer, &[]);
        let keyboard = make(I::WlKeyboard, 9, I::WlSeat, rq::wl_seat::get_keyboard, &[]);
        let get = rq::wl_data_device_manager::get_data_device;
        let clipboard = make(I::WlDataDevice, 3, I::WlDataDeviceManager, get, &[seat]);
        let get = rq::zwp_text_input_manager_v3::get_text_input;
        let input = make(I::ZwpTextInputV3, 1, I::ZwpTextInputManagerV3, get, &[seat]);
        let create = rq::wl_compositor::create_surface;
        let surface = make(
            I::WlSurface,
            compositor_version,
            I::WlCompositor,
            create,
            &[],
        );
        let get = rq::wp_fractional_scale_manager_v1::get_fractional_scale;
        let scales = I::WpFractionalScaleManagerV1;
        make(I::WpFractionalScaleV1, 1, scales, get, &[surface]);
        let get = rq::xdg_wm_base::get_xdg_surface;
        let xdg = make(I::XdgSurface, 6, I::XdgWmBase, get, &[surface]);
        let top = side.create(I::XdgToplevel, 6);
        side.say(Message::new(xdg, rq::xdg_surface::get_toplevel).word(top));
        let decoration = side.create(I::ZxdgToplevelDecorationV1, 1);
        let get = rq::zxdg_decoration_manager_v1::get_toplevel_decoration;
        side.say(Message::new(bound[&I::ZxdgDecorationManagerV1], get).words(&[decoration, top]));
        side.say(Message::new(top, rq::xdg_toplevel::set_title).text("title"));
        side.say(Message::new(surface, rq::wl_surface::commit));
        self.turn();
        Window {
            id,
            compositor: bound[&I::WlCompositor],
            base: bound[&I::XdgWmBase],
            seat,
            shm: bound[&I::WlShm],
            sources: bound[&I::WlDataDeviceManager],
            side,
            surface,
            xdg,
            top,
            pointer,
            keyboard,
            clipboard,
            input,
        }
    }

    /// The compositor gives the window a size.
    fn configure(&mut self, serial: u32, width: u32, height: u32) {
        let (top, xdg) = (
            self.screen.the(I::XdgToplevel),
            self.screen.the(I::XdgSurface),
        );
        let size = Message::new(top, ev::xdg_toplevel::configure).words(&[width, height]);
        self.screen.say(size.bytes(&4u32.to_ne_bytes()));
        self.event(Message::new(xdg, ev::xdg_surface::configure).word(serial));
    }

    /// The program draws a picture. Returns its buffer and the callback it waits for.
    fn draw(&mut self, window: &mut Window) -> (u32, u32) {
        let side = &mut window.side;
        let pool = side.create(I::WlShmPool, 1);
        let memory = File::open("/dev/zero").unwrap();
        let create = Message::new(window.shm, rq::wl_shm::create_pool);
        side.say(create.word(pool).word(4).fd(memory.into()));
        let buffer = side.create(I::WlBuffer, 1);
        let create = Message::new(pool, rq::wl_shm_pool::create_buffer);
        side.say(create.words(&[buffer, 0, 1, 1, 4, 0]));
        side.say(Message::new(pool, rq::wl_shm_pool::destroy));
        side.objects.remove(&pool);
        let callback = side.create(I::WlCallback, 1);
        side.say(Message::new(window.surface, rq::wl_surface::frame).word(callback));
        side.say(Message::new(window.surface, rq::wl_surface::attach).words(&[buffer, 0, 0]));
        side.say(Message::new(window.surface, rq::wl_surface::damage).words(&[0, 0, 1, 1]));
        side.say(Message::new(window.surface, rq::wl_surface::commit));
        self.turn();
        (buffer, callback)
    }

    /// A program that has the window and has drawn.
    fn first(&mut self) -> Window {
        let mut window = self.open(6);
        self.heard();
        self.configure(7, 800, 600);
        window.answer_configure(7);
        self.draw(&mut window);
        self.turn();
        window
    }
}

impl Window {
    fn heard(&mut self) -> Vec<String> {
        names(&self.side.hear())
    }

    fn answer_configure(&mut self, serial: u32) {
        self.side.hear();
        self.side
            .say(Message::new(self.xdg, rq::xdg_surface::ack_configure).word(serial));
    }
}

fn global(registry: u32, name: u32, face: I, version: u32) -> Message {
    Message::new(registry, ev::wl_registry::global)
        .word(name)
        .text(face.describe().name)
        .word(version)
}

fn names(heard: &[Heard]) -> Vec<String> {
    heard
        .iter()
        .map(|heard| format!("{}.{}", heard.face.describe().name, heard.name))
        .collect()
}

fn position(all: &[Heard], face: I, name: &str) -> usize {
    all.iter()
        .position(|heard| heard.face == face && heard.name == name)
        .unwrap_or_else(|| panic!("no {name} in {:?}", names(all)))
}

fn keymap(text: &str) -> OwnedFd {
    let path = std::env::temp_dir().join(format!("keymap-{}-{}", std::process::id(), text.len()));
    let mut file = File::options()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
    file.into()
}

#[test]
fn without_a_second_program_messages_only_change_their_numbers() {
    let mut stage = Stage::new();
    let mut window = stage.open(4);
    let heard = stage.screen.hear();
    let compositor = heard
        .iter()
        .find(|h| h.name == "bind" && h.words[0] == 1)
        .unwrap();
    // A later program may know the newest version, and gets the same window.
    assert_eq!(compositor.words[compositor.words.len() - 2], 6);
    assert!(!stage.proxy.stands());
    stage.configure(7, 800, 600);
    // An event this program's version doesn't have isn't told.
    let surface = stage.screen.the(I::WlSurface);
    stage.event(Message::new(surface, ev::wl_surface::preferred_buffer_scale).word(2));
    let told = window.heard();
    assert!(told.contains(&"xdg_surface.configure".into()));
    assert!(!told.contains(&"wl_surface.preferred_buffer_scale".into()));

    let (_, callback) = stage.draw(&mut window);
    assert!(stage.proxy.stands());
    assert!(stage.heard().ends_with(&["wl_surface.commit".into()]));
    let up = stage.screen.the(I::WlCallback);
    stage.event(Message::new(up, ev::wl_callback::done).word(5));
    stage.event(Message::new(1, ev::wl_display::delete_id).word(up));
    assert_eq!(window.heard(), ["wl_callback.done"]);
    assert!(!window.side.objects.contains_key(&callback));
}

#[test]
fn a_second_program_takes_over_the_window_as_it_is() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    let surface = stage.screen.the(I::WlSurface);
    let output = stage.screen.the(I::WlOutput);
    stage.event(Message::new(surface, ev::wl_surface::enter).word(output));
    let scale = stage.screen.the(I::WpFractionalScaleV1);
    stage.event(Message::new(scale, ev::wp_fractional_scale_v1::preferred_scale).word(180));
    stage.heard();
    old.heard();

    let mut new = stage.open(6);
    let told = new.side.hear();
    let configure = &told[position(&told, I::XdgToplevel, "configure")];
    assert_eq!(configure.words[..2], [800, 600]);
    assert_eq!(told[position(&told, I::XdgSurface, "configure")].words, [7]);
    assert_eq!(
        told[position(&told, I::WpFractionalScaleV1, "preferred_scale")].words,
        [180]
    );
    position(&told, I::WlSurface, "enter");
    new.answer_configure(7);
    let (first, _) = stage.draw(&mut new);
    let (second, _) = stage.draw(&mut new);
    assert_eq!(stage.proxy.pictures(new.id), 3);
    let told = new.side.hear();
    // The picture nobody saw is free again, the newest isn't.
    assert_eq!(told[position(&told, I::WlBuffer, "release")].object, first);
    assert!(
        !told
            .iter()
            .any(|h| h.name == "release" && h.object == second)
    );

    let before = stage.screen.hear();
    for said in &before {
        assert!(
            !matches!(said.face, I::WlSurface | I::XdgSurface | I::XdgToplevel),
            "seen before its time: {}",
            said.name
        );
    }
    let toplevel = stage.screen.the(I::XdgToplevel);

    stage.proxy.show(new.id).unwrap();
    stage.turn();
    let heard = stage.screen.hear();
    assert_eq!(stage.screen.the(I::XdgToplevel), toplevel);
    assert_eq!(stage.screen.the(I::WlSurface), surface);
    let of = |face| {
        heard
            .iter()
            .filter(move |h| h.face == face)
            .map(|h| h.name)
            .collect::<Vec<_>>()
    };
    assert!(!of(I::XdgToplevel).contains(&"destroy"));
    assert_eq!(of(I::ZxdgToplevelDecorationV1), Vec::<&str>::new());
    // One picture, and nothing is taken away before it's there.
    assert_eq!(
        of(I::WlSurface)
            .iter()
            .filter(|name| **name == "commit")
            .count(),
        1
    );
    assert_eq!(
        of(I::WlSurface)
            .iter()
            .filter(|name| **name == "attach")
            .count(),
        1
    );
    let attach = position(&heard, I::WlSurface, "attach");
    let commit = position(&heard, I::WlSurface, "commit");
    let destroyed = position(&heard, I::WlBuffer, "destroy");
    assert!(attach < commit && commit < destroyed);
    assert_ne!(heard[attach].words[0], heard[destroyed].object);
    // The devices are the same ones too.
    for face in [
        I::WlPointer,
        I::WlKeyboard,
        I::WlDataDevice,
        I::ZwpTextInputV3,
    ] {
        stage.screen.the(face);
    }
    // From here on it is the program with the window.
    stage.draw(&mut new);
    assert!(stage.heard().ends_with(&["wl_surface.commit".into()]));
    stage.configure(9, 640, 480);
    assert!(new.heard().ends_with(&["xdg_surface.configure".into()]));
}

#[test]
fn a_hidden_program_is_asked_for_pictures_though_nobody_sees_them() {
    let mut stage = Stage::new();
    let _old = stage.first();
    let mut new = stage.open(6);
    new.answer_configure(7);
    let (_, callback) = stage.draw(&mut new);
    thread::sleep(PACE);
    stage.turn();
    let told = new.side.hear();
    assert_eq!(
        told[position(&told, I::WlCallback, "done")].object,
        callback
    );
    assert!(!stage.proxy.paces());
}

#[test]
fn keys_and_presses_during_the_change_reach_the_new_program() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    let surface = stage.screen.the(I::WlSurface);
    let (keyboard, pointer) = (
        stage.screen.the(I::WlKeyboard),
        stage.screen.the(I::WlPointer),
    );
    let map = Message::new(keyboard, ev::wl_keyboard::keymap);
    stage.event(map.words(&[1, 6]).fd(keymap("a map")));
    let enter = Message::new(keyboard, ev::wl_keyboard::enter);
    stage.event(enter.words(&[20, surface]).bytes(&[]));
    let key = |serial, key, state| {
        Message::new(keyboard, ev::wl_keyboard::key).words(&[serial, 0, key, state])
    };
    stage.event(key(21, 29, 1));
    let modifiers = Message::new(keyboard, ev::wl_keyboard::modifiers);
    stage.event(modifiers.words(&[22, 4, 0, 0, 0]));
    let enter = Message::new(pointer, ev::wl_pointer::enter);
    stage.event(enter.words(&[23, surface, 256, 512]));
    let press = |serial, state| {
        Message::new(pointer, ev::wl_pointer::button).words(&[serial, 0, 272, state])
    };
    stage.event(press(24, 1));
    assert!(!stage.proxy.quiet(), "a button is down");
    stage.event(press(25, 0));
    assert!(stage.proxy.quiet());
    old.heard();

    let mut new = stage.open(6);
    let told = new.side.hear();
    // The map takes a while to read, so it comes early.
    position(&told, I::WlKeyboard, "keymap");
    new.answer_configure(7);
    stage.draw(&mut new);

    stage.proxy.hold();
    stage.event(key(30, 46, 1));
    stage.event(key(31, 46, 0));
    stage.event(press(32, 1));
    assert_eq!(old.heard(), Vec::<String>::new());
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    let told = new.side.hear();
    let of = |object: u32| {
        let all = told.iter().filter(|h| h.object == object);
        all.map(|h| (h.name, h.words.clone())).collect::<Vec<_>>()
    };
    let surface = new.surface;
    assert_eq!(
        of(new.keyboard),
        [
            // Control is still down.
            ("enter", vec![20, surface, 4, 29]),
            ("modifiers", vec![22, 4, 0, 0, 0]),
            ("key", vec![30, 0, 46, 1]),
            ("key", vec![31, 0, 46, 0]),
        ]
    );
    assert_eq!(
        of(new.pointer),
        [
            ("enter", vec![23, surface, 256, 512]),
            ("frame", vec![]),
            ("button", vec![32, 0, 272, 1]),
        ]
    );
}

#[test]
fn a_new_program_isnt_told_the_end_of_what_it_never_saw() {
    let mut stage = Stage::new();
    let _old = stage.first();
    let surface = stage.screen.the(I::WlSurface);
    let pointer = stage.screen.the(I::WlPointer);
    let enter = Message::new(pointer, ev::wl_pointer::enter);
    stage.event(enter.words(&[23, surface, 0, 0]));
    let button = Message::new(pointer, ev::wl_pointer::button);
    stage.event(button.words(&[24, 0, 272, 1]));
    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    let button = Message::new(pointer, ev::wl_pointer::button);
    stage.event(button.words(&[25, 0, 272, 0]));
    let told = new.side.hear();
    assert!(
        !told.iter().any(|h| h.name == "button"),
        "{:?}",
        names(&told)
    );
}

#[test]
fn what_the_old_program_copied_can_be_pasted_when_it_is_gone() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    let source = old.side.create(I::WlDataSource, 3);
    let create = rq::wl_data_device_manager::create_data_source;
    old.side.say(Message::new(old.sources, create).word(source));
    old.side
        .say(Message::new(source, rq::wl_data_source::offer).text("text/plain"));
    let select = Message::new(old.clipboard, rq::wl_data_device::set_selection);
    old.side.say(select.words(&[source, 1]));
    stage.turn();
    assert!(!stage.proxy.quiet(), "it's being fetched");
    let mut asked = old.side.hear();
    let send = asked.remove(position(&asked, I::WlDataSource, "send"));
    let mut pipe = File::from(send.fds.into_iter().next().unwrap());
    pipe.write_all(b"copied").unwrap();
    drop(pipe);
    stage.turn();
    assert!(stage.proxy.quiet());

    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    drop(old);
    stage.turn();
    stage.heard();
    let source = stage.screen.the(I::WlDataSource);
    let (mut reader, writer) = std::io::pipe().unwrap();
    let send = Message::new(source, ev::wl_data_source::send);
    stage.event(send.text("text/plain").fd(writer.into()));
    let mut pasted = String::new();
    reader.read_to_string(&mut pasted).unwrap();
    assert_eq!(pasted, "copied");

    // Something else is copied: nothing is kept for its own sake.
    stage.event(Message::new(source, ev::wl_data_source::cancelled));
    stage.screen.hear();
    assert!(stage.screen.all(I::WlDataSource).is_empty());
}

#[test]
fn a_new_program_knows_what_others_have_copied() {
    let mut stage = Stage::new();
    let _old = stage.first();
    let device = stage.screen.the(I::WlDataDevice);
    let offer = stage.screen.create(I::WlDataOffer, 3);
    stage
        .screen
        .say(Message::new(device, ev::wl_data_device::data_offer).word(offer));
    stage
        .screen
        .say(Message::new(offer, ev::wl_data_offer::offer).text("text/plain"));
    stage.event(Message::new(device, ev::wl_data_device::selection).word(offer));
    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    let told = new.side.hear();
    let known = told[position(&told, I::WlDataDevice, "data_offer")].words[0];
    assert_eq!(told[position(&told, I::WlDataOffer, "offer")].object, known);
    assert_eq!(
        told[position(&told, I::WlDataDevice, "selection")].words,
        [known]
    );
    let receive = Message::new(known, rq::wl_data_offer::receive);
    let (_reader, writer) = std::io::pipe().unwrap();
    new.side.say(receive.text("text/plain").fd(writer.into()));
    stage.turn();
    let heard = stage.screen.hear();
    assert_eq!(
        heard[position(&heard, I::WlDataOffer, "receive")].object,
        offer
    );
}

#[test]
fn a_window_stands_without_a_program() {
    let mut stage = Stage::new();
    let old = stage.first();
    let (keyboard, pointer) = (
        stage.screen.the(I::WlKeyboard),
        stage.screen.the(I::WlPointer),
    );
    let surface = stage.screen.the(I::WlSurface);
    let base = stage.screen.the(I::XdgWmBase);
    let enter = Message::new(keyboard, ev::wl_keyboard::enter);
    stage.event(enter.words(&[20, surface]).bytes(&[]));
    stage.event(Message::new(base, ev::xdg_wm_base::ping).word(50));
    stage.heard();
    let id = old.id;
    drop(old);
    assert_eq!(stage.turn(), [id]);
    assert!(stage.proxy.stands());
    stage.turn();
    // What the program was asked is answered for it, so nobody calls the window dead.
    assert_eq!(stage.heard(), ["xdg_wm_base.pong"]);
    stage.event(Message::new(base, ev::xdg_wm_base::ping).word(51));
    assert_eq!(stage.heard(), ["xdg_wm_base.pong"]);
    let enter = Message::new(pointer, ev::wl_pointer::enter);
    stage.event(enter.words(&[21, surface, 0, 0]));
    let button = Message::new(pointer, ev::wl_pointer::button);
    stage.event(button.words(&[22, 0, 272, 1]));
    let key = Message::new(keyboard, ev::wl_keyboard::key);
    stage.event(key.words(&[23, 0, 30, 1]));

    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    assert_eq!(stage.screen.the(I::WlSurface), surface);
    let told = names(&new.side.hear());
    assert!(
        told.contains(&"wl_keyboard.key".into()),
        "typed for the window: {told:?}"
    );
    assert!(told.contains(&"wl_pointer.enter".into()));
    // Pressed on a picture that couldn't answer.
    assert!(!told.contains(&"wl_pointer.button".into()));
}

#[test]
fn a_click_on_close_waits_for_the_next_program() {
    let mut stage = Stage::new();
    drop(stage.first());
    stage.turn();
    let top = stage.screen.the(I::XdgToplevel);
    stage.event(Message::new(top, ev::xdg_toplevel::close));
    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    assert!(new.heard().contains(&"xdg_toplevel.close".into()));
}

/// A program that takes its window apart as our toolkit does.
fn take_away(stage: &mut Stage, window: &mut Window) {
    let decoration = window.side.the(I::ZxdgToplevelDecorationV1);
    for (object, opcode) in [
        (decoration, rq::zxdg_toplevel_decoration_v1::destroy),
        (window.top, rq::xdg_toplevel::destroy),
        (window.xdg, rq::xdg_surface::destroy),
        (window.surface, rq::wl_surface::destroy),
    ] {
        window.side.say(Message::new(object, opcode));
    }
    stage.turn();
}

#[test]
fn a_program_that_falls_apart_leaves_its_window_to_the_next_one() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    let (surface, top) = (
        stage.screen.the(I::WlSurface),
        stage.screen.the(I::XdgToplevel),
    );
    stage.proxy.says_when(old.id, false);
    stage.heard();
    take_away(&mut stage, &mut old);
    assert_eq!(stage.heard(), Vec::<String>::new());
    assert!(stage.proxy.stands());
    assert_eq!(stage.proxy.falls_apart(), Some(old.id));
    // The program is told the same as ever.
    old.heard();
    assert!(!old.side.objects.contains_key(&old.surface));
    drop(old);
    stage.turn();
    assert!(stage.proxy.stands());
    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    assert!(stage.heard().contains(&"wl_surface.commit".into()));
    assert_eq!(stage.screen.the(I::WlSurface), surface);
    assert_eq!(stage.screen.the(I::XdgToplevel), top);
}

#[test]
fn a_window_goes_when_its_program_says_so_before_or_after() {
    let gone = [
        "zxdg_toplevel_decoration_v1.destroy",
        "xdg_toplevel.destroy",
        "xdg_surface.destroy",
        "wl_surface.destroy",
    ];
    for said_first in [true, false] {
        let mut stage = Stage::new();
        let mut old = stage.first();
        stage.proxy.says_when(old.id, false);
        stage.heard();
        if said_first {
            stage.proxy.says_when(old.id, true);
        }
        take_away(&mut stage, &mut old);
        // Said on another connection, it may come later than what it's about.
        stage.proxy.says_when(old.id, true);
        stage.turn();
        assert_eq!(stage.heard(), gone);
        assert!(!stage.proxy.stands());
        assert_eq!(stage.proxy.falls_apart(), None);
    }
}

#[test]
fn a_picture_half_said_is_finished_after_the_change() {
    let mut stage = Stage::new();
    let _old = stage.first();
    let mut new = stage.open(6);
    new.answer_configure(7);
    let (buffer, _) = stage.draw(&mut new);
    let surface = new.surface;
    let attach = Message::new(surface, rq::wl_surface::attach);
    new.side.say(attach.words(&[buffer, 0, 0]));
    stage.turn();
    stage.heard();
    stage.proxy.show(new.id).unwrap();
    new.side.say(Message::new(surface, rq::wl_surface::commit));
    stage.turn();
    let heard = stage.screen.hear();
    let of_pictures = heard
        .iter()
        .filter(|heard| heard.face == I::WlSurface)
        .map(|heard| heard.name)
        .filter(|name| matches!(*name, "attach" | "commit"));
    assert_eq!(
        of_pictures.collect::<Vec<_>>(),
        ["attach", "commit", "attach", "commit"]
    );
}

#[test]
fn a_number_that_went_to_another_object_is_no_picture_any_more() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    stage.heard();
    let shown = stage.screen.the(I::WlBuffer);
    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.heard();
    let buffer = old.side.the(I::WlBuffer);
    old.side.say(Message::new(buffer, rq::wl_buffer::destroy));
    stage.turn();
    // The compositor frees the number, and the next object gets it.
    stage.heard();
    stage.turn();
    let source = new.side.create(I::WlDataSource, 3);
    let create = rq::wl_data_device_manager::create_data_source;
    new.side.say(Message::new(new.sources, create).word(source));
    stage.turn();
    stage.heard();
    assert_eq!(stage.screen.the(I::WlDataSource), shown);
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    stage.heard();
    assert_eq!(stage.screen.the(I::WlDataSource), shown);
}

#[test]
fn a_program_that_makes_itself_a_new_window_goes_on_with_that() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    stage.proxy.says_when(old.id, false);
    take_away(&mut stage, &mut old);
    assert_eq!(stage.proxy.falls_apart(), Some(old.id));
    stage.heard();
    let side = &mut old.side;
    let surface = side.create(I::WlSurface, 6);
    side.say(Message::new(old.compositor, rq::wl_compositor::create_surface).word(surface));
    let xdg = side.create(I::XdgSurface, 6);
    let get = Message::new(old.base, rq::xdg_wm_base::get_xdg_surface);
    side.say(get.words(&[xdg, surface]));
    let top = side.create(I::XdgToplevel, 6);
    side.say(Message::new(xdg, rq::xdg_surface::get_toplevel).word(top));
    stage.turn();
    assert_eq!(stage.proxy.falls_apart(), None);
    let heard = stage.heard();
    assert!(heard.contains(&"xdg_toplevel.destroy".into()));
    assert!(heard.ends_with(&["xdg_surface.get_toplevel".into()]));
}

#[test]
fn keys_wait_while_a_program_falls_apart() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    let (surface, keyboard, top) = (
        stage.screen.the(I::WlSurface),
        stage.screen.the(I::WlKeyboard),
        stage.screen.the(I::XdgToplevel),
    );
    let enter = Message::new(keyboard, ev::wl_keyboard::enter);
    stage.event(enter.words(&[20, surface]).bytes(&[]));
    stage.proxy.says_when(old.id, false);
    take_away(&mut stage, &mut old);
    old.heard();
    let key = Message::new(keyboard, ev::wl_keyboard::key);
    stage.event(key.words(&[21, 0, 46, 1]));
    stage.event(Message::new(top, ev::xdg_toplevel::close));
    assert_eq!(old.heard(), Vec::<String>::new());
    drop(old);
    stage.turn();
    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    let told = new.heard();
    assert!(told.contains(&"wl_keyboard.key".into()));
    assert!(told.contains(&"xdg_toplevel.close".into()));
}

#[test]
fn a_program_that_has_left_can_still_have_closed_its_window() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    let id = old.id;
    stage.proxy.says_when(id, false);
    take_away(&mut stage, &mut old);
    drop(old);
    assert_eq!(stage.turn(), [id]);
    assert!(stage.proxy.stands());
    stage.heard();
    // Of another one that would be no news.
    stage.proxy.says_when(id + 1, true);
    assert!(stage.proxy.stands());
    stage.proxy.says_when(id, true);
    stage.turn();
    assert!(!stage.proxy.stands());
    assert!(stage.heard().contains(&"xdg_toplevel.destroy".into()));
}

#[test]
fn a_program_that_closes_its_window_has_time_but_no_more_than_it_was_told() {
    let now = Instant::now();
    let mut until = Until::default();
    until.closes(now);
    assert_eq!(until.first(), None);
    until.leaves(now, true, false);
    assert_eq!(until.first(), Some(now + TO_END));
    let said = now + Duration::from_secs(1);
    until.closes(said);
    assert_eq!(until.first(), Some(said + TO_END_ASKED));
    // It says so at the end of the time it was given.
    let mut until = Until {
        told: Some(now + TO_END_ASKED),
        ..Until::default()
    };
    let late = now + Duration::from_secs(19);
    until.leaves(late, true, false);
    until.closes(late);
    assert_eq!(until.first(), Some(now + TO_END_ASKED));
}

#[test]
fn a_decoration_taken_away_alone_can_be_had_again_or_goes_with_the_window() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    stage.proxy.says_when(old.id, false);
    let kept = stage.screen.the(I::ZxdgToplevelDecorationV1);
    let manager = old.side.the(I::ZxdgDecorationManagerV1);
    let destroy = rq::zxdg_toplevel_decoration_v1::destroy;
    let decoration = old.side.the(I::ZxdgToplevelDecorationV1);
    old.side.say(Message::new(decoration, destroy));
    stage.turn();
    old.heard();
    stage.heard();
    let again = old.side.create(I::ZxdgToplevelDecorationV1, 1);
    let get = rq::zxdg_decoration_manager_v1::get_toplevel_decoration;
    old.side
        .say(Message::new(manager, get).words(&[again, old.top]));
    let set = rq::zxdg_toplevel_decoration_v1::set_mode;
    old.side.say(Message::new(again, set).word(2));
    stage.turn();
    let heard = stage.screen.hear();
    // A second one would end the connection.
    assert_eq!(
        names(&heard),
        [
            "zxdg_toplevel_decoration_v1.unset_mode",
            "zxdg_toplevel_decoration_v1.set_mode"
        ]
    );
    assert!(heard.iter().all(|heard| heard.object == kept));

    old.side.say(Message::new(again, destroy));
    stage.turn();
    assert_eq!(stage.heard(), Vec::<String>::new());
    // The rest of the window only goes after its decoration.
    stage.proxy.says_when(old.id, true);
    old.side
        .say(Message::new(old.top, rq::xdg_toplevel::destroy));
    stage.turn();
    assert_eq!(
        stage.heard(),
        [
            "zxdg_toplevel_decoration_v1.destroy",
            "xdg_toplevel.destroy"
        ]
    );
}

#[test]
fn an_input_method_counts_only_the_new_programs_words() {
    let mut stage = Stage::new();
    let mut old = stage.first();
    let surface = stage.screen.the(I::WlSurface);
    let input = stage.screen.the(I::ZwpTextInputV3);
    stage.event(Message::new(input, ev::zwp_text_input_v3::enter).word(surface));
    for _ in 0..3 {
        old.side
            .say(Message::new(old.input, rq::zwp_text_input_v3::commit));
    }
    let word = Message::new(input, ev::zwp_text_input_v3::preedit_string);
    stage.event(word.text("ni").words(&[0, 2]));
    stage.event(Message::new(input, ev::zwp_text_input_v3::done).word(3));
    assert!(!stage.proxy.quiet(), "a word is half typed");
    stage.event(Message::new(input, ev::zwp_text_input_v3::done).word(3));
    assert!(stage.proxy.quiet());

    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.draw(&mut new);
    stage.heard();
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    let heard = stage.screen.hear();
    let said = heard
        .iter()
        .filter(|h| h.face == I::ZwpTextInputV3)
        .map(|h| h.name);
    assert_eq!(said.collect::<Vec<_>>(), ["disable", "commit"]);
    let told = new.side.hear();
    assert_eq!(
        told[position(&told, I::ZwpTextInputV3, "enter")].words,
        [new.surface]
    );
    new.side
        .say(Message::new(new.input, rq::zwp_text_input_v3::enable));
    new.side
        .say(Message::new(new.input, rq::zwp_text_input_v3::commit));
    stage.turn();
    stage.event(Message::new(input, ev::zwp_text_input_v3::done).word(5));
    let told = new.side.hear();
    assert_eq!(told[position(&told, I::ZwpTextInputV3, "done")].words, [1]);
}

#[test]
fn a_popup_of_a_hidden_program_belongs_to_the_window_and_waits_with_it() {
    let mut stage = Stage::new();
    let _old = stage.first();
    let mut new = stage.open(6);
    new.answer_configure(7);
    stage.heard();
    let side = &mut new.side;
    let positioner = side.create(I::XdgPositioner, 6);
    side.say(Message::new(new.base, rq::xdg_wm_base::create_positioner).word(positioner));
    let surface = side.create(I::WlSurface, 6);
    side.say(Message::new(new.compositor, rq::wl_compositor::create_surface).word(surface));
    let xdg = side.create(I::XdgSurface, 6);
    let get = Message::new(new.base, rq::xdg_wm_base::get_xdg_surface);
    side.say(get.words(&[xdg, surface]));
    let popup = side.create(I::XdgPopup, 6);
    let get = Message::new(xdg, rq::xdg_surface::get_popup);
    side.say(get.words(&[popup, new.xdg, positioner]));
    side.say(Message::new(surface, rq::wl_surface::commit));
    stage.turn();
    let heard = stage.screen.hear();
    let window = stage.screen.all(I::XdgSurface)[0];
    assert_eq!(
        heard[position(&heard, I::XdgSurface, "get_popup")].words[1],
        window
    );
    assert_eq!(heard.last().unwrap().name, "commit");
    let window_surface = new.surface;
    new.surface = surface;
    stage.draw(&mut new);
    assert!(!stage.heard().contains(&"wl_surface.attach".into()));
    new.surface = window_surface;
    stage.draw(&mut new);
    stage.proxy.show(new.id).unwrap();
    stage.turn();
    let heard = stage.screen.hear();
    let shown = heard
        .iter()
        .filter(|h| h.name == "commit" && h.face == I::WlSurface);
    let shown: Vec<u32> = shown.map(|h| h.object).collect();
    let surfaces = stage.screen.all(I::WlSurface);
    assert_eq!(shown.len(), 2);
    // The window last, so that everything appears at once.
    assert_eq!(shown[1], surfaces[0]);
}

#[test]
fn many_changes_leave_nothing_behind() {
    let mut stage = Stage::new();
    let mut has = stage.first();
    let mut counts = Vec::new();
    for _ in 0..30 {
        let mut new = stage.open(6);
        new.answer_configure(7);
        stage.draw(&mut new);
        stage.proxy.show(new.id).unwrap();
        stage.turn();
        stage.screen.hear();
        stage.turn();
        has = new;
        counts.push(stage.screen.objects.len());
    }
    // What can't be destroyed in Wayland, or only with the devices that came from it: the
    // globals each program binds.
    let each = GLOBALS.len();
    let grown = counts[29] - counts[9];
    assert!(grown <= 20 * each, "{grown} objects more after 20 changes");
    for face in [
        I::WlSurface,
        I::XdgToplevel,
        I::WlPointer,
        I::WlKeyboard,
        I::WlDataDevice,
    ] {
        stage.screen.the(face);
    }
    stage.draw(&mut has);
    assert!(stage.heard().ends_with(&["wl_surface.commit".into()]));
}

#[test]
fn a_program_that_talks_nonsense_only_loses_itself() {
    let mut stage = Stage::new();
    let _old = stage.first();
    let mut new = stage.open(6);
    stage.heard();
    new.side.say(Message::new(4000, 3).word(1));
    assert_eq!(stage.turn(), [new.id]);
    assert!(stage.proxy.stands());
    assert!(!stage.heard().contains(&"xdg_toplevel.destroy".into()));
    let _ = (new.seat, new.top, Duration::ZERO);
}

#[test]
fn a_program_that_is_gone_is_replaced_by_the_selected_one() {
    let runs = |program: &str| {
        let start = Start {
            program: program.into(),
            arguments: vec!["--window".into()],
            tried: None,
            crashed: None,
        };
        let there = there(&start, |gone| Some(gone.with_file_name("selected")));
        assert_eq!(there.arguments, start.arguments);
        there.program.clone()
    };
    assert_eq!(runs("/nowhere/cagents-ui"), "/nowhere/selected");
    assert_eq!(runs("/bin/sh"), "/bin/sh");
    // The one who starts it looks for this one.
    assert_eq!(runs("cagents-ui"), "cagents-ui");
}
