//! Which repository a checkout's `origin` is, for deciding without asking the
//! person that checkouts on two computers are one project.
//!
//! A wrong match puts another repository's work under a project's name, so
//! everything uncertain is no identity at all, and the person links the two
//! by hand. An address means the same repository on every computer only on a
//! public forge: `git@localhost:me/app`, a name on the local network and an
//! alias in `~/.ssh/config` each depend on who reads them. That is also why
//! this isn't `remote_repository_key`, which looks for GitHub repositories
//! on any host.

/// The forges whose addresses mean one repository everywhere. All of them
/// treat paths that differ only in letter case as the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Forge {
    GitHub,
    GitLab,
    Codeberg,
    Bitbucket,
}

impl Forge {
    /// The forge that serves HTTPS on `host`, and its port.
    fn over_https(host: &str) -> Option<(Self, u16)> {
        let forge = match host.to_ascii_lowercase().as_str() {
            "github.com" => Self::GitHub,
            "gitlab.com" => Self::GitLab,
            "codeberg.org" => Self::Codeberg,
            "bitbucket.org" => Self::Bitbucket,
            _ => return None,
        };
        Some((forge, 443))
    }

    /// The forge that serves SSH on `host`, and its port. Some offer another
    /// host for networks that let only port 443 out.
    fn over_ssh(host: &str) -> Option<(Self, u16)> {
        Some(match host.to_ascii_lowercase().as_str() {
            "github.com" => (Self::GitHub, 22),
            "ssh.github.com" => (Self::GitHub, 443),
            "gitlab.com" => (Self::GitLab, 22),
            "altssh.gitlab.com" => (Self::GitLab, 443),
            "codeberg.org" => (Self::Codeberg, 22),
            "bitbucket.org" => (Self::Bitbucket, 22),
            "altssh.bitbucket.org" => (Self::Bitbucket, 443),
            _ => return None,
        })
    }

    /// The host that serves its repositories over HTTPS.
    fn host(self) -> &'static str {
        match self {
            Self::GitHub => "github.com",
            Self::GitLab => "gitlab.com",
            Self::Codeberg => "codeberg.org",
            Self::Bitbucket => "bitbucket.org",
        }
    }

    /// Whether a repository can be `depth` names deep.
    fn holds(self, depth: usize) -> bool {
        match self {
            Self::GitLab => depth >= 2,
            Self::GitHub | Self::Codeberg | Self::Bitbucket => depth == 2,
        }
    }
}

/// A repository's owner or groups and its name, as an address gives them. Only
/// [`parse`](Self::parse) makes one, so that two spellings the forges take for
/// one repository are equal.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepositoryPath(String);

impl RepositoryPath {
    /// The names a repository's path is made of, in lower case, without the
    /// `.git` and trailing slashes that every listed forge ignores.
    pub fn parse(path: &str) -> Result<Self, Unproven> {
        let path = path.trim_end_matches('/');
        let path = path
            .strip_suffix(".git")
            .unwrap_or(path)
            .to_ascii_lowercase();
        let plain = path.split('/').all(|name| {
            !matches!(name, "" | "." | "..")
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        });
        // No forge lets a name end in `.git`, so nobody knows what a second
        // one, or one in capitals, leads to.
        if !plain || path.ends_with(".git") {
            return Err(Unproven::Path);
        }
        Ok(Self(path))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The account or groups it is in.
    fn owner(&self) -> &str {
        self.0.rsplit_once('/').map_or("", |(owner, _)| owner)
    }

    /// How many names it is made of.
    fn depth(&self) -> usize {
        self.0.split('/').count()
    }
}

/// One repository on a public forge. Two are equal only if both addresses
/// led to the same one when they were read.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OriginIdentity {
    forge: Forge,
    path: RepositoryPath,
}

impl OriginIdentity {
    /// An address that leads to it from any computer, and that
    /// [`FetchUrl::parse`] reads as it again. It is made from what is known
    /// here, so it holds nothing else the configured address did.
    pub fn address(&self) -> String {
        format!("https://{}/{}", self.forge.host(), self.path.as_str())
    }

    /// Whether `other` could be this repository from before or after it was
    /// renamed: a forge goes on leading from the old name to the new. A fork
    /// has another owner, and so does a repository that was given away, which
    /// nothing here tells from one.
    pub(super) fn may_be_renamed(&self, other: &Self) -> bool {
        self.forge == other.forge
            && self.path != other.path
            && self.path.owner() == other.path.owner()
    }
}

/// Why a project's repository isn't known for certain.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Unproven {
    /// It hasn't been read, or couldn't be. It may be any repository, also
    /// a second clone of one that is known.
    Unread,
    /// The project is a plain folder.
    Folder,
    /// Nothing is at its path now.
    Missing,
    /// The project is part of another repository.
    Submodule,
    NoOrigin,
    Malformed,
    /// A folder, or a protocol that proves nothing about who answered.
    Protocol,
    /// An SSH account of somebody's own. The forges have only `git`.
    SshUser,
    /// The computer's SSH configuration didn't say for certain where the
    /// address leads. It may be the repository of this path on any forge.
    Unresolved {
        path: RepositoryPath,
    },
    /// The host isn't one of the listed forges.
    Host,
    Port,
    Path,
}

impl Unproven {
    /// Whether the project may still be a clone of `origin`.
    pub(super) fn may_be(&self, origin: &OriginIdentity) -> bool {
        match self {
            Self::Unread => true,
            Self::Unresolved { path } => *path == origin.path,
            _ => false,
        }
    }

    /// Whether the project has commits of a repository its address doesn't
    /// name, so that only they can say it is no second clone.
    pub(super) fn leaves_it_to_history(&self) -> bool {
        match self {
            Self::NoOrigin
            | Self::Malformed
            | Self::Protocol
            | Self::SshUser
            | Self::Unresolved { .. }
            | Self::Host
            | Self::Port
            | Self::Path => true,
            Self::Unread | Self::Folder | Self::Missing | Self::Submodule => false,
        }
    }
}

/// Where SSH connects for an address, by the configuration of the computer
/// the checkout is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshHost {
    pub hostname: String,
    pub port: u16,
    pub user: String,
}

impl SshHost {
    /// Reads what `ssh -G` printed. `None` when it doesn't say who answers: a
    /// proxy can lead to another server than the one named, and a host key
    /// alias says that the key to expect is another name's. `ssh` prints the
    /// three only when they are set.
    pub fn from_configuration(printed: &str) -> Option<Self> {
        let value = |name: &str| {
            printed
                .lines()
                .filter_map(|line| line.split_once(' '))
                .find_map(|(key, value)| (key == name).then_some(value))
        };
        if ["proxycommand", "proxyjump", "hostkeyalias"]
            .into_iter()
            .any(|name| value(name).is_some_and(|set| set != "none"))
        {
            return None;
        }
        Some(Self {
            hostname: value("hostname")?.to_owned(),
            port: value("port")?.parse().ok()?,
            user: value("user")?.to_owned(),
        })
    }
}

/// Longer than any address a listed forge has.
pub const MAX_URL_BYTES: usize = 2048;

/// The address Git fetches `origin` from. It never holds the credentials an
/// address can carry, so printing one gives none away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchUrl {
    route: Route,
    path: RepositoryPath,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Route {
    Https {
        host: String,
        port: u16,
    },
    Ssh {
        host: String,
        port: Option<u16>,
        /// Whether the address names the user `git`, or leaves it to the
        /// configuration.
        as_git: bool,
    },
}

impl FetchUrl {
    /// `url` is what `git remote get-url origin` prints. The configured
    /// `remote.origin.url` isn't enough: `url.*.insteadOf` can send it to
    /// another server.
    pub fn parse(url: &str) -> Result<Self, Unproven> {
        // A `?`, `#` or `\` ends the host for some readers and not others.
        if url.len() > MAX_URL_BYTES
            || !url
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'?' | b'#' | b'\\'))
        {
            return Err(Unproven::Malformed);
        }
        let (ssh, authority, path) = if let Some((scheme, rest)) = url.split_once("://") {
            let ssh = match scheme {
                "https" => false,
                "ssh" => true,
                _ => return Err(Unproven::Protocol),
            };
            let (authority, path) = rest.split_once('/').ok_or(Unproven::Malformed)?;
            (ssh, authority, path)
        } else {
            // As Git reads it, a slash before the first colon makes a folder.
            match url.split_once(':') {
                Some((authority, path)) if !authority.contains('/') => {
                    (true, authority, path.strip_prefix('/').unwrap_or(path))
                }
                _ => return Err(Unproven::Protocol),
            }
        };
        let (user, address) = match authority.rsplit_once('@') {
            Some((user, address)) => (Some(user), address),
            None => (None, authority),
        };
        if user.is_some_and(|user| user.contains('@')) {
            return Err(Unproven::Malformed);
        }
        let (host, port) = match address.split_once(':') {
            Some((host, port)) => (host, Some(port_number(port)?)),
            None => (address, None),
        };
        // A leading dash would be an option to `ssh`.
        if host.is_empty()
            || host.starts_with('-')
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(Unproven::Malformed);
        }
        let host = host.to_owned();
        let route = if ssh {
            // An address that names a user overrides the configuration.
            if user.is_some_and(|user| user != "git") {
                return Err(Unproven::SshUser);
            }
            Route::Ssh {
                host,
                port,
                as_git: user.is_some(),
            }
        } else {
            Route::Https {
                host,
                port: port.unwrap_or(443),
            }
        };
        Ok(Self {
            route,
            path: RepositoryPath::parse(path)?,
        })
    }

    /// The repository's path on whichever server this address leads to.
    pub fn path(&self) -> &RepositoryPath {
        &self.path
    }

    /// The arguments with which `ssh` says where this address leads, for
    /// [`SshHost::from_configuration`]. `None` when it doesn't use SSH.
    pub fn ssh_arguments(&self) -> Option<Vec<String>> {
        let Route::Ssh { host, port, as_git } = &self.route else {
            return None;
        };
        let mut arguments = vec!["-G".to_owned()];
        if *as_git {
            arguments.extend(["-l".to_owned(), "git".to_owned()]);
        }
        if let Some(port) = port {
            arguments.extend(["-p".to_owned(), port.to_string()]);
        }
        arguments.extend(["--".to_owned(), host.clone()]);
        Some(arguments)
    }

    /// The repository this address leads to. An SSH address needs `ssh`, as
    /// resolved on the computer the checkout is on.
    pub fn identity(&self, ssh: Option<&SshHost>) -> Result<OriginIdentity, Unproven> {
        let ((forge, expected), port) = match &self.route {
            Route::Https { host, port } => (Forge::over_https(host).ok_or(Unproven::Host)?, *port),
            Route::Ssh { .. } => {
                let ssh = ssh.ok_or_else(|| Unproven::Unresolved {
                    path: self.path.clone(),
                })?;
                let served = Forge::over_ssh(&ssh.hostname).ok_or(Unproven::Host)?;
                if ssh.user != "git" {
                    return Err(Unproven::SshUser);
                }
                (served, ssh.port)
            }
        };
        if port != expected {
            return Err(Unproven::Port);
        }
        if !forge.holds(self.path.depth()) {
            return Err(Unproven::Path);
        }
        Ok(OriginIdentity {
            forge,
            path: self.path.clone(),
        })
    }
}

fn port_number(digits: &str) -> Result<u16, Unproven> {
    // Parsing alone would take a sign.
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Unproven::Malformed);
    }
    digits.parse().map_err(|_| Unproven::Malformed)
}

#[cfg(test)]
mod tests;
