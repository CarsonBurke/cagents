//! Whether a login on a device can be tried without anything asking the
//! person for something, so that it may be tried without a press.
//!
//! `BatchMode` ends SSH's own questions, and no others. A security key still
//! waits for a touch, an agent can ask before it signs or unlocks a key, and a
//! jump host's or proxy's program starts without `BatchMode`. So only what is
//! known to ask nothing counts, and any doubt leaves the login to a press.
//!
//! Nor is one tried again that can only be refused again, since a device may
//! shut out a computer that keeps failing: see [`LoginMeans`].

use super::saved;
use super::shared_ssh::{self, Multiplexing};
use super::ssh_diagnostics::refused_host_key;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::hash::{DefaultHasher, Hash, Hasher as _};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long OpenSSH's agent has to list its keys, which it does at once.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
const LIST_LIMIT: usize = 256 * 1024;
/// More than any public key takes.
const PUBLIC_KEY_LIMIT: u64 = 64 * 1024;
/// The most files of `~/.ssh` looked at for the keys an agent holds.
const MOST_FILES: usize = 1024;

/// What a login on a device would be made with now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Login {
    /// Whether it asks the person for nothing.
    pub asks_nothing: bool,
    pub means: LoginMeans,
}

/// The keys, settings and accepted host keys of a login, told apart from
/// others but not kept: a login refused with the same ones is refused again,
/// unless something changed on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoginMeans {
    login: u64,
    host_keys: u64,
}

impl LoginMeans {
    pub fn of(login: &impl Hash, host_keys: &impl Hash) -> Self {
        Self {
            login: digest(login),
            host_keys: digest(host_keys),
        }
    }

    /// Whether these may get further than `refused` did, which ended with
    /// `reason`. Accepting a host key helps only where that was refused.
    pub fn differ_from(self, refused: Self, reason: &str) -> bool {
        self.login != refused.login
            || self.host_keys != refused.host_keys && refused_host_key(reason)
    }
}

fn digest(of: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    of.hash(&mut hasher);
    hasher.finish()
}

/// What signing in to saved device `name` takes now, or `None` where that
/// can't be told. It connects to nothing, and reads no private key. Call it
/// off the UI thread.
pub fn login_now(name: &str) -> Option<Login> {
    let device = saved(name).ok()??;
    let configuration = shared_ssh::configuration_of(&device.host)?;
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let here = Here {
        home: set("HOME")?.into(),
        agent: set("SSH_AUTH_SOCK").map(PathBuf::from),
        within_ssh: set("SSH_CONNECTION").is_some(),
    };
    let carried = Multiplexing::of(Some(&configuration)).carries();
    Some(here.login(&configuration, carried, agents_keys))
}

/// What SSH started here finds, besides its configuration.
struct Here {
    home: PathBuf,
    /// The agent of the environment.
    agent: Option<PathBuf>,
    /// Whether this runs in an SSH session, whose agent can be one on the
    /// computer it came from.
    within_ssh: bool,
}

/// What a device's configuration has SSH sign in with.
struct Settings {
    agent: Option<PathBuf>,
    identities: Vec<PathBuf>,
    certificates: Vec<PathBuf>,
    /// Where host keys that were accepted are.
    host_keys: Vec<PathBuf>,
    /// One of them can ask for something, or only SSH can tell.
    may_ask: bool,
}

/// What an agent holds.
#[derive(Hash)]
enum Held {
    /// No agent is there to ask.
    Nobody,
    /// It isn't known to ask nothing, so it is left alone, or it didn't say.
    Unlisted,
    /// Its public keys, a line each.
    Keys(String),
}

impl Here {
    /// By what `ssh -G` printed for the device, with `list` as
    /// [`agents_keys`]. An open connection of the person's own that `carried`
    /// it would make it no login at all.
    fn login(
        &self,
        configuration: &str,
        carried: bool,
        list: impl FnOnce(&Path) -> Option<String>,
    ) -> Login {
        let settings = self.settings(configuration);
        let held = self.held(settings.agent.as_deref(), list);
        let identities = &settings.identities;
        // A key kept in a file has no question of its own: SSH passes over one
        // that needs a passphrase.
        let asks_nothing = carried
            || !settings.may_ask
                && identities.iter().all(|identity| in_software(identity))
                && self.signs_unasked(&held, identities);
        let files: Vec<_> = identities
            .iter()
            .flat_map(|identity| [stamp(identity), stamp(&beside(identity, "-cert.pub"))])
            .chain(settings.certificates.iter().map(|path| stamp(path)))
            .collect();
        let host_keys: Vec<_> = settings.host_keys.iter().map(|path| stamp(path)).collect();
        Login {
            asks_nothing,
            means: LoginMeans::of(&(configuration, carried, held, files), &host_keys),
        }
    }

    fn settings(&self, configuration: &str) -> Settings {
        let mut settings = Settings {
            agent: self.agent.clone(),
            identities: Vec::new(),
            certificates: Vec::new(),
            host_keys: Vec::new(),
            may_ask: false,
        };
        for line in configuration.lines() {
            let Some((option, value)) = line.split_once(' ') else {
                continue;
            };
            match option {
                "proxycommand" | "proxyjump" | "pkcs11provider" if value != "none" => {
                    settings.may_ask = true;
                }
                // The others ask before a key is added, or used from then on.
                "addkeystoagent" if !matches!(value, "false" | "no" | "true" | "yes") => {
                    settings.may_ask = true;
                }
                "identityagent" => match value {
                    "SSH_AUTH_SOCK" => {}
                    "none" => settings.agent = None,
                    path => {
                        settings.agent = self.path(path);
                        settings.may_ask |= settings.agent.is_none();
                    }
                },
                "identityfile" if value != "none" => match self.path(value) {
                    Some(path) => settings.identities.push(path),
                    None => settings.may_ask = true,
                },
                "certificatefile" => settings.certificates.extend(self.path(value)),
                "userknownhostsfile" | "globalknownhostsfile" => {
                    let paths = value.split_whitespace();
                    settings
                        .host_keys
                        .extend(paths.filter_map(|path| self.path(path)));
                }
                _ => {}
            }
        }
        settings
    }

    /// `value` as a path, or `None` for one only SSH can complete.
    fn path(&self, value: &str) -> Option<PathBuf> {
        if value.contains(['%', '$']) {
            return None;
        }
        match value.strip_prefix("~/") {
            Some(rest) => Some(self.home.join(rest)),
            None => Path::new(value).is_absolute().then(|| value.into()),
        }
    }

    /// What the agent at `socket` holds. Only OpenSSH's is asked, by `list`.
    fn held(&self, socket: Option<&Path>, list: impl FnOnce(&Path) -> Option<String>) -> Held {
        match socket.map(Path::canonicalize) {
            None => Held::Nobody,
            Some(Err(error)) if error.kind() == io::ErrorKind::NotFound => Held::Nobody,
            Some(Ok(socket)) if self.is_openssh_agent(&socket) => {
                list(&socket).map_or(Held::Unlisted, Held::Keys)
            }
            Some(_) => Held::Unlisted,
        }
    }

    /// Whether an agent signs with whatever it `held` and asks nothing.
    /// OpenSSH's does, for keys that were added from files here: others can
    /// stand for a card, or for a security key. One added with `ssh-add -c`
    /// asks to be allowed, and nothing tells that beforehand.
    fn signs_unasked(&self, held: &Held, identities: &[PathBuf]) -> bool {
        let keys = match held {
            Held::Nobody => return true,
            Held::Unlisted => return false,
            Held::Keys(keys) => keys,
        };
        let mut keys = keys
            .lines()
            .filter(|line| !line.trim().is_empty())
            .peekable();
        if keys.peek().is_none() {
            return true;
        }
        let from_files = self.keys_in_files(identities);
        keys.all(|line| {
            key_of(line)
                .is_some_and(|(kind, key)| !on_security_key(kind) && from_files.contains(key))
        })
    }

    /// Whether `socket` is where OpenSSH, or the service a system starts it
    /// as, puts its own agent's. Others, such as a desktop's keyring, a
    /// password manager or GnuPG, have places of their own, and ask.
    fn is_openssh_agent(&self, socket: &Path) -> bool {
        let part = |path: Option<&Path>| {
            path.and_then(Path::file_name)
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned()
        };
        let (directory, name) = (part(socket.parent()), part(Some(socket)));
        // `sshd` names the way to another computer's agent like this one's.
        let started_here = directory.starts_with("ssh-")
            && name.strip_prefix("agent.").is_some_and(|process| {
                !process.is_empty() && process.bytes().all(|byte| byte.is_ascii_digit())
            })
            && !self.within_ssh;
        started_here
            // Since OpenSSH 10.1, where `sshd` has a name of its own.
            || directory == "agent" && name.starts_with("s.") && name.contains(".agent.")
            // Services of Linux distributions, and of macOS.
            || matches!(&*name, "ssh-agent" | "ssh-agent.socket" | "openssh_agent")
            || directory.starts_with("com.apple.launchd.") && name == "Listeners"
    }

    /// The public keys, as written, of private keys kept in `identities` and
    /// in `~/.ssh`.
    fn keys_in_files(&self, identities: &[PathBuf]) -> HashSet<String> {
        let files = std::fs::read_dir(self.home.join(".ssh"))
            .into_iter()
            .flatten()
            .take(MOST_FILES)
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                (path.extension() == Some(OsStr::new("pub"))).then(|| path.with_extension(""))
            });
        identities
            .iter()
            .cloned()
            .chain(files)
            .filter(|private| private.is_file())
            .flat_map(|private| [".pub", "-cert.pub"].map(|end| beside(&private, end)))
            .filter_map(|public| {
                let text = read_public(&public).ok()?;
                key_of(&text).map(|(_, key)| key.to_owned())
            })
            .collect()
    }
}

/// Whether using identity file `path`, if it is there, needs no security key,
/// by the public key beside it. One without that is in doubt.
fn in_software(path: &Path) -> bool {
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    }
    // Settings can name a public key, for the agent that holds the other.
    let public = if path.extension() == Some(OsStr::new("pub")) {
        path.to_owned()
    } else {
        beside(path, ".pub")
    };
    read_public(&public)
        .is_ok_and(|text| key_of(&text).is_some_and(|(kind, _)| !on_security_key(kind)))
}

/// When the file at `path` was last written, and its size, if there is one.
fn stamp(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let file = path.metadata().ok()?;
    Some((file.modified().ok(), file.len()))
}

/// `path` with `end` after its whole name.
fn beside(path: &Path, end: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(end);
    path.into()
}

fn read_public(path: &Path) -> io::Result<String> {
    // Opening anything else, such as a pipe, could wait.
    if !path.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(PUBLIC_KEY_LIMIT)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// The type and the key itself of a public key as OpenSSH writes one.
fn key_of(line: &str) -> Option<(&str, &str)> {
    let mut words = line.split_whitespace();
    Some((words.next()?, words.next()?))
}

/// `sk-ssh-ed25519@openssh.com` and its like.
fn on_security_key(kind: &str) -> bool {
    kind.contains("sk-")
}

/// The public keys the agent at `socket` holds, a line each, none when no
/// agent answers there, or `None` where that can't be told.
fn agents_keys(socket: &Path) -> Option<String> {
    use crate::process::{CommandSpec, SystemProcessExecutor};
    let output = SystemProcessExecutor
        .execute_here(
            &CommandSpec::new("ssh-add")
                .arg("-L")
                .env("SSH_AUTH_SOCK", socket)
                .timeout(LIST_TIMEOUT)
                .output_limits(LIST_LIMIT, LIST_LIMIT),
        )
        .ok()?;
    match output.exit_code {
        Some(0) => String::from_utf8(output.stdout).ok(),
        // It holds none, or there is no agent.
        Some(1 | 2) => Some(String::new()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const SOFTWARE: &str = "ssh-ed25519 AAAAsoftware me@laptop";
    const TOUCHED: &str = "sk-ssh-ed25519@openssh.com AAAAtouched me@laptop";

    /// A home with a key, `held` in an agent whose socket is at `agent`.
    struct Fixture {
        home: tempfile::TempDir,
        agent: &'static str,
        held: Option<&'static str>,
        within_ssh: bool,
    }

    impl Fixture {
        fn new(agent: &'static str, held: &'static str) -> Self {
            let fixture = Self {
                home: tempfile::tempdir().unwrap(),
                agent,
                held: Some(held),
                within_ssh: false,
            };
            fixture.file(".ssh/id_ed25519", "private");
            fixture.file(".ssh/id_ed25519.pub", SOFTWARE);
            fixture.file(agent, "");
            fixture
        }

        fn file(&self, path: &str, text: &str) {
            let path = self.home.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn asks_nothing(&self, configuration: &str) -> bool {
            self.login(configuration).asks_nothing
        }

        fn login(&self, configuration: &str) -> Login {
            let home = self.home.path().to_owned();
            Here {
                agent: Some(home.join(self.agent)),
                home,
                within_ssh: self.within_ssh,
            }
            .login(configuration, false, |_| self.held.map(str::to_owned))
        }
    }

    const AGENT: &str = "ssh-AbCdEf/agent.123";
    /// As `ssh -G` prints it, where the second is a key nobody has.
    const PLAIN: &str = "user me\naddkeystoagent false\nidentityfile ~/.ssh/id_ed25519\nidentityfile ~/.ssh/id_ed25519_sk\n";

    #[test]
    fn a_key_openssh_holds_or_reads_here_asks_nothing() {
        assert!(Fixture::new(AGENT, SOFTWARE).asks_nothing(PLAIN));
        // One that was locked, and has nothing to sign with yet.
        assert!(Fixture::new(AGENT, "").asks_nothing(PLAIN));
        for service in [
            ".ssh/agent/s.AbCd.agent.EfGh",
            "run/ssh-agent.socket",
            "run/openssh_agent",
            "com.apple.launchd.AbCd/Listeners",
        ] {
            assert!(
                Fixture::new(service, SOFTWARE).asks_nothing(PLAIN),
                "{service}"
            );
        }
        // Without an agent, SSH reads the file or passes over it.
        let keyring = Fixture::new("keyring/ssh", SOFTWARE);
        assert!(keyring.asks_nothing(&format!("{PLAIN}identityagent none\n")));
        std::fs::remove_file(keyring.home.path().join("keyring/ssh")).unwrap();
        assert!(keyring.asks_nothing(PLAIN));
    }

    const REFUSED: &str = "me@studio: Permission denied (publickey)";

    /// What a person changes here to be let in, and nothing else, has the
    /// login tried again.
    #[test]
    fn a_login_differs_by_its_keys_and_settings() {
        let mut fixture = Fixture::new(AGENT, "");
        let refused = fixture.login(PLAIN).means;
        let differs = |fixture: &Fixture, configuration: &str| {
            fixture
                .login(configuration)
                .means
                .differ_from(refused, REFUSED)
        };
        fixture.file(".ssh/known", "studio");
        assert!(!differs(&fixture, PLAIN), "a file no setting names");
        assert!(differs(&fixture, &PLAIN.replace("user me", "user you")));
        fixture.held = Some(SOFTWARE);
        assert!(differs(&fixture, PLAIN), "a key was unlocked");
        fixture.held = Some("");
        assert!(!differs(&fixture, PLAIN));
        fixture.file(".ssh/id_ed25519-cert.pub", "a new certificate");
        assert!(differs(&fixture, PLAIN));
        std::fs::remove_file(fixture.home.path().join(".ssh/id_ed25519-cert.pub")).unwrap();
        fixture.file(".ssh/id_ed25519", "another private key");
        assert!(differs(&fixture, PLAIN));
    }

    #[test]
    fn an_accepted_host_key_helps_only_where_one_was_refused() {
        let fixture = Fixture::new(AGENT, SOFTWARE);
        let known = format!("{PLAIN}userknownhostsfile ~/.ssh/known_hosts ~/.ssh/known_hosts2\n");
        let refused = fixture.login(&known).means;
        fixture.file(".ssh/known_hosts", "studio ssh-ed25519 AAAAhost");
        let accepted = fixture.login(&known).means;
        assert!(accepted.differ_from(refused, "Host key verification failed"));
        assert!(!accepted.differ_from(refused, REFUSED));
        assert!(!accepted.differ_from(accepted, "Host key verification failed"));
    }

    #[test]
    fn whatever_may_ask_for_a_touch_or_a_passphrase_waits_for_a_press() {
        // A security key, held by the agent or named in the settings.
        assert!(!Fixture::new(AGENT, TOUCHED).asks_nothing(PLAIN));
        let named = Fixture::new(AGENT, SOFTWARE);
        named.file(".ssh/id_ed25519_sk", "private");
        assert!(!named.asks_nothing(PLAIN), "its kind isn't known");
        named.file(".ssh/id_ed25519_sk.pub", TOUCHED);
        assert!(!named.asks_nothing(PLAIN));

        // A card's key has no private key in a file.
        let card = Fixture::new(AGENT, "ssh-rsa AAAAcard cardno:1");
        assert!(!card.asks_nothing(PLAIN));
        card.file(".ssh/card.pub", "ssh-rsa AAAAcard cardno:1");
        assert!(!card.asks_nothing(PLAIN));

        // Agents that ask by themselves, also behind a plain name.
        for agent in [
            "gcr/ssh",
            "keyring/ssh",
            "gnupg/S.gpg-agent.ssh",
            ".1password/agent.sock",
            ".ssh/agent/s.AbCd.sshd.EfGh",
        ] {
            assert!(
                !Fixture::new(agent, SOFTWARE).asks_nothing(PLAIN),
                "{agent}"
            );
        }
        let mut linked = Fixture::new("gcr/ssh", SOFTWARE);
        symlink(
            linked.home.path().join("gcr/ssh"),
            linked.home.path().join("ssh-agent.socket"),
        )
        .unwrap();
        linked.agent = "ssh-agent.socket";
        assert!(!linked.asks_nothing(PLAIN));
        // One on the computer an SSH session came from.
        let mut forwarded = Fixture::new(AGENT, SOFTWARE);
        forwarded.within_ssh = true;
        assert!(!forwarded.asks_nothing(PLAIN));
        // One that can't be asked what it holds.
        let mut silent = Fixture::new(AGENT, SOFTWARE);
        silent.held = None;
        assert!(!silent.asks_nothing(PLAIN));

        let plain = Fixture::new(AGENT, SOFTWARE);
        for setting in [
            "proxyjump jump",
            "proxycommand tunnel studio",
            "pkcs11provider /usr/lib/card.so",
            "addkeystoagent ask",
            "addkeystoagent confirm",
            "identityagent ~/.1password/%u.sock",
            "identityfile ${KEYS}/studio",
        ] {
            assert!(
                !plain.asks_nothing(&format!("{PLAIN}{setting}\n")),
                "{setting}"
            );
        }
    }
}
