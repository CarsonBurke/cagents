//! How this program gets a window from another one, and what only one program
//! of a window can hold.
//!
//! A window goes from program to program when the background service becomes
//! another version's. Here is the side of the program that takes it over; what
//! the one before it does is in `app::succession`.

use std::{
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use cagents::{
    instance::{
        self, UiActivation, UiActivationListener, WindowLease, ui_options::TAKE_OVER_ARGUMENT,
    },
    terminal_ipc::any_version::{self, Hello},
    window_words::{Facts, Heard, Listener, Program, Speaker, Word},
};

use crate::app::Opening;

/// For the service of this version to serve. The host waits less.
const SERVED: Duration = Duration::from_secs(20);
/// Between two looks for it.
const LOOK: Duration = Duration::from_millis(50);
const ANSWER: Duration = Duration::from_secs(2);
/// For a program that was killed to be gone from what it held.
const KILLED: Duration = Duration::from_secs(1);
/// For one that failed by itself, which may still write what it owes and tell
/// the person about it. Its window has no other program by then.
pub const FAILED: Duration = Duration::from_secs(20);

/// The folder of the version this program runs from, whose `bin` holds it, as
/// the service names its own.
pub fn own_tree() -> Option<PathBuf> {
    let executable = cagents::process::current_executable().ok()?;
    let bin = executable.parent()?;
    (bin.file_name()? == "bin").then(|| bin.parent().map(Path::to_owned))?
}

/// This end of the conversation with the window's host.
pub struct Words {
    pub speaker: Speaker,
    pub listener: Listener,
    /// Whether the host is a keeper, which outlives both programs.
    pub keeper: bool,
}

/// The window is somebody else's, or nobody's: this program ends without a
/// trace.
#[derive(Debug, thiserror::Error)]
#[error("this window is not handed over")]
pub struct NotOurs;

/// The computer this window belongs to can't be reached now. The program that
/// has the window goes on, and nothing is wrong with this version, so no host
/// may take this for a crash.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Unreached(pub std::io::Error);

/// Why this program ends without its window having been on screen. Its host
/// knows, and the window goes on elsewhere, so the person needn't.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Told(pub Box<dyn std::error::Error>);

/// What taking over a window yielded, and whether the local daemon confirmed
/// that this binary's version tree is actively serving.
#[derive(Debug, PartialEq, Eq)]
pub struct Taken {
    pub facts: Facts,
    pub daemon_verified: bool,
}

impl Words {
    /// Waits until this computer's service is the one of `own`, says that this
    /// program is ready, and waits for the window.
    ///
    /// Also where the window belongs to another computer: that one's service
    /// goes to another version by itself, and this program speaks with it as
    /// with one that has.
    pub fn take(&mut self, own: &Path) -> Result<Taken, Box<dyn std::error::Error>> {
        let socket = cagents::terminal_ipc::local_daemon_socket_path()?;
        self.take_once(SERVED, || {
            any_version::hello(&socket, Instant::now() + ANSWER)
                .is_ok_and(|service| serves(&service, own))
        })
    }

    fn take_once(
        &mut self,
        within: Duration,
        mut served: impl FnMut() -> bool,
    ) -> Result<Taken, Box<dyn std::error::Error>> {
        let until = Instant::now() + within;
        let mut given = None;
        while !served() {
            if Instant::now() >= until {
                // Nobody else has a window that was given already, but the
                // local daemon never confirmed this binary's version tree.
                return given
                    .map(|facts| Taken {
                        facts,
                        daemon_verified: false,
                    })
                    .ok_or_else(|| {
                        "the background service of this version doesn't serve yet".into()
                    });
            }
            if given.is_some() {
                std::thread::sleep(LOOK);
            } else {
                given = self.hear(Some(Instant::now() + LOOK))?;
            }
        }
        if let Some(facts) = given {
            return Ok(Taken {
                facts,
                daemon_verified: true,
            });
        }
        // A host that is gone is heard of right after.
        let _ = self.speaker.say(Word::Ready);
        loop {
            if let Some(facts) = self.hear(None)? {
                return Ok(Taken {
                    facts,
                    daemon_verified: true,
                });
            }
        }
    }

    fn hear(&mut self, until: Option<Instant>) -> Result<Option<Facts>, NotOurs> {
        match self.listener.hear(until) {
            Heard::Word(Word::Yours(facts), _) => Ok(Some(facts)),
            Heard::Word(Word::End | Word::Leave, _) => Err(NotOurs),
            Heard::Word(..) | Heard::Nothing => Ok(None),
            // A window that closes says so to its host, which then ends this
            // program. One that is gone without a word crashed.
            Heard::End if !self.keeper => Ok(Some(Facts::new())),
            Heard::End => Err(NotOurs),
        }
    }
}

/// The service of the version before still answers while the next one starts,
/// and may speak the same protocol.
fn serves(service: &Hello, own: &Path) -> bool {
    service.serving && service.tree.as_deref() == Some(own)
}

/// Takes the lease of `slot`, which another program lets go `within` this
/// time. Only `trial_takeover == true` (confirmed by a live serving daemon for
/// this binary's tree) uses [`WindowLease::acquire_for_takeover`].
pub fn lease(slot: &str, within: Duration, trial_takeover: bool) -> std::io::Result<WindowLease> {
    let until = Instant::now() + within;
    loop {
        let attempt = if trial_takeover {
            WindowLease::acquire_for_takeover(slot)
        } else {
            WindowLease::acquire(false, Some(slot))
        };
        match attempt {
            Err(_) if Instant::now() < until => std::thread::sleep(LOOK),
            taken => return taken,
        }
    }
}

/// What only one program of a window can hold, besides its database.
pub struct Hold {
    held: Mutex<Option<Held>>,
    take: Box<dyn Fn() -> std::io::Result<Held> + Send + Sync>,
}

/// Held until it is dropped.
type Held = Box<dyn Send>;

impl Hold {
    /// `activations` goes on hearing who asks for this window when everything
    /// is taken back.
    pub fn of(
        lease: WindowLease,
        listener: UiActivationListener,
        activations: async_channel::Sender<UiActivation>,
    ) -> Self {
        let trial_takeover = lease.is_trial_takeover();
        // Whoever asks for the window meanwhile waits for the lease, rather
        // than being told that this program raises it.
        let held = |listener, lease| -> Held { Box::new((listener, lease)) };
        Self {
            held: Mutex::new(Some(held(listener, lease))),
            take: Box::new(move || {
                let lease = self::lease(instance::window_slot(), KILLED, trial_takeover)?;
                let listener = UiActivationListener::bind(activations.clone())?;
                Ok(held(listener, lease))
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn taken_with(
        take: impl Fn() -> std::io::Result<Held> + Send + Sync + 'static,
    ) -> Self {
        Self {
            held: Mutex::new(Some(take().unwrap())),
            take: Box::new(take),
        }
    }

    pub(crate) fn let_go(&self) {
        drop(self.held().take());
    }

    pub(crate) fn take_back(&self) -> std::io::Result<()> {
        let held = (self.take)()?;
        *self.held() = Some(held);
        Ok(())
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Option<Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a window needs to go to another program later.
pub struct Succession {
    pub(crate) hold: std::sync::Arc<Hold>,
    pub(crate) opening: Option<Opening>,
    /// How to start this window's program again.
    pub(crate) me: Program,
    /// See [`cagents::window_words::TRIED`].
    pub(crate) tried: Option<u32>,
    /// See [`cagents::window_words::AFTER_CRASH`].
    pub(crate) after_crash: Option<String>,
    /// With whoever is there to host the window, a keeper from the first
    /// program on, and otherwise only for the first moments of one that took
    /// the window over.
    pub(crate) words: Option<Words>,
    /// What the program before said of the window.
    pub(crate) facts: Facts,
}

impl Succession {
    pub fn of(
        hold: std::sync::Arc<Hold>,
        opening: Option<Opening>,
        tried: Option<u32>,
        after_crash: Option<String>,
        words: Option<Words>,
        facts: Facts,
    ) -> std::io::Result<Self> {
        let mut arguments = Vec::new();
        if let Some(device) = cagents::device::selected() {
            arguments.extend(["--device", &device.name, "--device-window-scoped"]);
        }
        arguments.extend(["--window", instance::window_slot()]);
        let me = Program {
            program: cagents::process::current_executable()?,
            arguments: arguments.into_iter().map(str::to_owned).collect(),
        };
        Ok(Self {
            hold,
            opening,
            me,
            tried,
            after_crash,
            words,
            facts,
        })
    }
}

/// `me` as the program that takes this window over.
pub(crate) fn successor(program: PathBuf, me: &Program) -> Program {
    let mut arguments = me.arguments.clone();
    arguments.push(TAKE_OVER_ARGUMENT.to_owned());
    Program { program, arguments }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::window_words;

    #[test]
    fn only_the_service_of_its_own_version_makes_it_ready() {
        let own = Path::new("/versions/2");
        let service = |tree: &str, serving| Hello {
            protocol: 7,
            tree: Some(tree.into()),
            serving,
            ..Hello::default()
        };
        assert!(serves(&service("/versions/2", true), own));
        assert!(!serves(&service("/versions/2", false), own));
        // The one before, which speaks the same protocol.
        assert!(!serves(&service("/versions/1", true), own));
        assert!(!serves(
            &Hello {
                tree: None,
                ..service("", true)
            },
            own
        ));
    }

    fn words(keeper: bool) -> (Words, std::os::unix::net::UnixStream) {
        let (mine, host) = window_words::pair().unwrap();
        let (speaker, listener) = window_words::on(mine).unwrap();
        (
            Words {
                speaker,
                listener,
                keeper,
            },
            host,
        )
    }

    /// Without a keeper the host lives in the program before. If that crashes
    /// while this one is about to take its window, the window goes on here.
    #[test]
    fn a_window_whose_program_crashed_goes_on_here_but_not_a_closed_one() {
        let (mut orphan, host) = words(false);
        drop(host);
        assert_eq!(orphan.hear(None).unwrap(), Some(Facts::new()));

        let (mut closed, host) = words(false);
        let (host, _listener) = window_words::on(host).unwrap();
        host.say(Word::End).unwrap();
        assert!(closed.hear(None).is_err());

        let (mut kept, host) = words(true);
        drop(host);
        assert!(kept.hear(None).is_err());
    }

    /// The window has no other program then, whether the service comes back or
    /// not.
    #[test]
    fn a_window_whose_program_crashes_before_the_service_is_back_is_not_lost() {
        let (mut orphan, host) = words(false);
        drop(host);
        let mut looks = 0;
        let served = || {
            looks += 1;
            looks > 2
        };
        assert_eq!(
            orphan.take_once(SERVED, served).unwrap(),
            Taken {
                facts: Facts::new(),
                daemon_verified: true,
            },
            "it says it is ready to nobody"
        );
        assert_eq!(looks, 3);

        let (mut orphan, host) = words(false);
        drop(host);
        let within = Duration::from_millis(100);
        assert_eq!(
            orphan.take_once(within, || false).unwrap(),
            Taken {
                facts: Facts::new(),
                daemon_verified: false,
            },
            "timeout fallback without a verified daemon must not claim daemon_verified"
        );

        let (mut waiting, _host) = words(false);
        assert!(waiting.take_once(within, || false).is_err());
    }
}
