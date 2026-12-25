//! Cloning a repository in a terminal the person watches, where Git can ask
//! for what it needs and say what went wrong.
//!
//! The address and the folder reach the script only through its environment,
//! and what was typed is never repeated in an error: it may hold a password.

use std::path::Path;

use url::{Host, Position, Url};

use crate::{git_requirement, login_script, model::LaunchRecipe};

const ADDRESS: &str = "CAGENTS_CLONE_ADDRESS";
const FOLDER: &str = "CAGENTS_CLONE_FOLDER";

/// The script's exit where the repository is in its folder, but the terminal
/// says something about it to read first.
pub const LOOK_FIRST: i32 = 3;

const NOT_AN_ADDRESS: &str =
    "Enter a repository's address, like https://github.com/owner/repository.";
const NOT_ALLOWED: &str = "Use an https:// or SSH address.";
const HAS_LOGIN: &str = "Remove what comes before the @ in the address.";
const NOT_GITHUBS_USER: &str =
    "Use git before the @ in the address, like git@github.com:owner/repository.";

/// What `/bin/sh` runs. It deletes nothing. A folder that already holds
/// something is only looked at, so running it again is always safe.
/// [`login_script`] says why it holds no single quote and no backslash.
const SCRIPT: &str = r#"
address=$CAGENTS_CLONE_ADDRESS
folder=$CAGENTS_CLONE_FOLDER
printf "Cloning %s" "$address"; echo
printf "into %s" "$folder"; echo
echo
if ! git --version >/dev/null 2>&1; then
  echo "GIT_IS_MISSING"
  exit 1
fi
if [ -e "$folder/.git" ]; then
  origin=$(git --git-dir="$folder/.git" config --get remote.origin.url)
  if [ "$origin" != "$address" ]; then
    echo "There is already a repository in that folder. If it is the one you want, open it with Open folder. Otherwise clone into a different folder."
    exit 1
  fi
  if git --git-dir="$folder/.git" rev-parse --verify --quiet HEAD >/dev/null; then
    if [ -e "$(git --git-dir="$folder/.git" rev-parse --git-path index)" ]; then
      echo "It is already there."
    else
      echo "The repository is there, but a clone may still be running or was cut off, so files may be missing."
    fi
    exit 3
  fi
  echo "That folder holds a copy with no commits. A clone may still be running there, or one was cut off. If none is running, delete the folder, then try again."
  exit 1
fi
if [ -e "$folder" ] && [ -n "$(ls -A "$folder" 2>&1)" ]; then
  echo "There are already files in that folder. Clone into a different one."
  exit 1
fi
if git clone --progress -- "$address" "$folder"; then
  exit 0
fi
echo
if [ -e "$folder/.git" ]; then
  echo "The repository is there, but some of its files may be missing. Git says why above."
  exit 3
fi
case "$address" in
  https://github.com/*)
    echo "If Git could not read a username above, GitHub found no public repository at that address."
    echo "Check the address. If the repository is private, Git has to be signed in to GitHub first."
    echo "With GitHub CLI, from https://cli.github.com, run this in a terminal, then try again:"
    echo "  gh auth login"
    ;;
esac
exit 1
"#;

fn script() -> String {
    let missing = git_requirement::missing().replace('\'', "\u{2019}");
    SCRIPT.replace("GIT_IS_MISSING", &missing)
}

/// A repository to clone, at an address Git may be given. It has no `Debug`,
/// as an address on a private server can say more than a log should.
pub struct Source {
    address: String,
    name: String,
    github_https: bool,
}

/// What the command to clone starts with, before its address.
const COMMAND: &str = "git clone ";

/// What the tokens of GitHub and GitLab start with.
const TOKENS: [&str; 7] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
];

/// Whether `typed`, finished or not, may hold a password or a token: any login
/// but Git's own over SSH, or what may yet become one, what a server can be
/// told after a `?` or a `#`, and everything around the address, such as an
/// assignment or an option of the command.
pub fn may_hold_secret(typed: &str) -> bool {
    const SCHEMES: [&str; 3] = ["https://", "http://", "ssh://"];
    let typed = typed.trim();
    let typed = typed.strip_prefix(COMMAND).unwrap_or(typed).trim();
    // Not the colon of a scheme, or the space of the command, that is only
    // half there.
    if COMMAND.starts_with(typed) || SCHEMES.iter().any(|scheme| scheme.starts_with(typed)) {
        return false;
    }
    let address = SCHEMES
        .iter()
        .find_map(|scheme| typed.strip_prefix(scheme))
        .unwrap_or(typed);
    let after_login = address.strip_prefix("git@");
    address.contains(char::is_whitespace)
        || TOKENS.iter().any(|token| address.contains(token))
        || after_login
            .unwrap_or(address)
            .contains(['@', '?', '#', '='])
        || (after_login.is_none() && address.contains(':'))
}

impl Source {
    /// Reads what a person typed or pasted: an address, a page of a
    /// repository on its host, `owner/repository` for GitHub, or a whole
    /// `git clone` command.
    pub fn parse(typed: &str) -> Result<Self, &'static str> {
        let typed = typed.trim();
        let typed = typed.strip_prefix(COMMAND).unwrap_or(typed).trim();
        if typed.is_empty()
            || typed.contains(|character: char| {
                character.is_whitespace() || character.is_control() || character == '\\'
            })
        {
            return Err(NOT_AN_ADDRESS);
        }
        if typed.contains("://") {
            return Self::from_url(typed);
        }
        // Git's `transport::address`, which can name a program to run.
        if typed.contains("::") {
            return Err(NOT_ALLOWED);
        }
        if typed.starts_with(['/', '.', '~', '-']) {
            return Err(NOT_AN_ADDRESS);
        }
        if let Some((host, path)) = typed.split_once(':')
            && !host.contains('/')
        {
            return Self::from_ssh(host, path);
        }
        let parts: Vec<_> = typed.trim_end_matches('/').split('/').collect();
        if let Some((user, _)) = parts[0].split_once('@') {
            // An SSH address with a slash where its colon goes.
            return Err(if user == "git" {
                NOT_AN_ADDRESS
            } else {
                HAS_LOGIN
            });
        }
        match (parts.len(), parts[0].contains('.')) {
            (2, false) => Self::from_url(&format!("https://github.com/{}/{}", parts[0], parts[1])),
            (3.., true) => Self::from_url(&format!("https://{typed}")),
            _ => Err(NOT_AN_ADDRESS),
        }
    }

    /// `[user@]host:path`, which Git reads as SSH.
    fn from_ssh(login: &str, path: &str) -> Result<Self, &'static str> {
        // `user:token@host/path`, typed without its scheme.
        if path.contains('@') {
            return Err(HAS_LOGIN);
        }
        let (user, host) = match login.split_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, login),
        };
        let path = path.trim_end_matches('/');
        // `https:/host/path` and `C:/folder` have the same shape.
        let other = host.len() == 1
            || ["http", "https", "ssh"]
                .iter()
                .any(|scheme| host.eq_ignore_ascii_case(scheme));
        if user.is_some_and(|user| !is_plain(user))
            || !is_plain(host)
            || other
            || path.is_empty()
            || path.starts_with('-')
        {
            return Err(NOT_AN_ADDRESS);
        }
        if let Some(user) = user {
            check_ssh_user(user, host)?;
        }
        Self::named(
            format!("{login}:{path}"),
            path.rsplit('/').next().unwrap_or(path),
            false,
        )
    }

    fn from_url(typed: &str) -> Result<Self, &'static str> {
        let mut url = Url::parse(typed).map_err(|_| NOT_AN_ADDRESS)?;
        if url.password().is_some() {
            return Err(HAS_LOGIN);
        }
        let github = matches!(url.host_str(), Some("github.com" | "www.github.com"));
        if github && url.scheme() == "http" {
            url.set_scheme("https").map_err(|()| NOT_AN_ADDRESS)?;
        }
        let https = match url.scheme() {
            "https" => true,
            "ssh" => false,
            _ => return Err(NOT_ALLOWED),
        };
        let host_is_plain = match url.host() {
            Some(Host::Domain(host)) => is_plain(host),
            Some(Host::Ipv4(_) | Host::Ipv6(_)) => true,
            None => false,
        };
        if !host_is_plain || !(url.username().is_empty() || https || is_plain(url.username())) {
            return Err(NOT_AN_ADDRESS);
        }
        if https && !url.username().is_empty() {
            // GitHub's own addresses have no name in them, so one there is a
            // token. Others put the person's name in, which Git can do without.
            if github {
                return Err(HAS_LOGIN);
            }
            url.set_username("").map_err(|()| NOT_AN_ADDRESS)?;
        } else if !url.username().is_empty() {
            check_ssh_user(url.username(), url.host_str().unwrap_or_default())?;
        }
        // A slash in a password that starts with digits ends the address's host
        // early: `u:12/x@host` is port 12 of `u`. Without a port, an `@` there
        // is part of an ordinary address.
        if url[Position::BeforePath..].contains('@') && names_port(typed) {
            return Err(HAS_LOGIN);
        }
        url.set_query(None);
        url.set_fragment(None);

        // GitHub has a repository's pages beneath it, and GitLab has them
        // after a `-`, as its groups can be nested.
        let mut segments: Vec<_> = url
            .path()
            .split('/')
            .filter(|segment| !segment.is_empty())
            .take_while(|segment| github || *segment != "-")
            .map(str::to_owned)
            .collect();
        if github {
            segments.truncate(2);
        }
        let fewest = if github { 2 } else { 1 };
        if segments.len() < fewest {
            return Err(NOT_AN_ADDRESS);
        }
        let name = segments.pop().unwrap_or_default();
        let github_https = github && https && url.port().is_none();
        if github_https {
            let repository = name.strip_suffix(".git").unwrap_or(&name);
            let address = format!("https://github.com/{}/{repository}.git", segments[0]);
            return Self::named(address, repository, true);
        }
        segments.push(name);
        url.set_path(&format!("/{}", segments.join("/")));
        Self::named(url.into(), &segments[segments.len() - 1], false)
    }

    /// `last` is what the address ends in, which Git names the folder for.
    fn named(address: String, last: &str, github_https: bool) -> Result<Self, &'static str> {
        let name = last.strip_suffix(".git").unwrap_or(last);
        if matches!(name, "" | "." | "..")
            || name.eq_ignore_ascii_case(".git")
            || name.starts_with('-')
        {
            return Err(NOT_AN_ADDRESS);
        }
        Ok(Self {
            address,
            name: name.to_owned(),
            github_https,
        })
    }

    /// The folder Git would make for it.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Whether the host in `url` has a port typed after it, also its scheme's own,
/// which [`Url::port`] leaves out.
fn names_port(url: &str) -> bool {
    let after_scheme = url.split_once(':').map_or(url, |(_, rest)| rest);
    let authority = after_scheme
        .trim_start_matches('/')
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    // An IPv6 address has colons of its own, in brackets.
    let after_address = authority.rsplit(']').next().unwrap_or_default();
    after_address.contains(':')
}

/// Whether `part` is a host or a user as `ssh` takes them, and no option.
fn is_plain(part: &str) -> bool {
    !part.is_empty()
        && !part.starts_with('-')
        && part
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
}

/// Refuses a token where an SSH address has its user, who is public.
fn check_ssh_user(user: &str, host: &str) -> Result<(), &'static str> {
    // GitHub's one user, and those of an organization's SSH certificates.
    if ["github.com", "www.github.com", "ssh.github.com"]
        .iter()
        .any(|github| host.eq_ignore_ascii_case(github))
    {
        return if user == "git" || user.starts_with("org-") {
            Ok(())
        } else {
            Err(NOT_GITHUBS_USER)
        };
    }
    if TOKENS.iter().any(|token| user.starts_with(token)) {
        Err(HAS_LOGIN)
    } else {
        Ok(())
    }
}

/// Turns `shell`, the terminal a person would open, into one that clones
/// `source` into `folder`, an absolute path.
pub fn recipe(source: &Source, folder: &str, shell: LaunchRecipe) -> LaunchRecipe {
    let mut recipe = login_script::recipe(&script(), shell);
    let mut set = |name: &str, value: &str| {
        recipe.environment.insert(name.to_owned(), value.to_owned());
    };
    set(ADDRESS, &source.address);
    set(FOLDER, folder);
    // The address was read as one of these. This holds Git to it.
    set("GIT_ALLOW_PROTOCOL", "https:ssh");
    if source.github_https {
        // GitHub asks for a password where a repository is private or isn't
        // there, and accepts none. The script says what helps instead.
        set("GIT_TERMINAL_PROMPT", "0");
        // Set to nothing, it stops the window Git would ask in, its own
        // setting's and `SSH_ASKPASS`'s too. Unset, it would not.
        set("GIT_ASKPASS", "");
    }
    recipe
}

/// Where `recipe` clones to, if it is one of [`recipe`]'s, also from another
/// version of cagents.
pub fn folder(recipe: &LaunchRecipe) -> Option<&Path> {
    if !login_script::runs_one(recipe) {
        return None;
    }
    recipe.environment.get(FOLDER).map(Path::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(typed: &str) -> Result<(String, String), &'static str> {
        Source::parse(typed).map(|source| (source.address, source.name))
    }

    #[test]
    fn only_an_address_without_a_login_is_kept_as_it_is_typed() {
        for typed in [
            "",
            "own",
            "owner/repo",
            "git cl",
            "https:",
            "git clone https:/",
            "https://git",
            "https://github.com/o/r",
            "https://github.com/o/r.git",
            "git@github.com:o/r.git",
            "git clone https://github.com/o/r.git",
            "git clone git@github.com:o/r.git",
            "ssh://git@host/o/r",
        ] {
            assert!(!may_hold_secret(typed), "{typed}");
        }
        for typed in [
            "https://me:hun",
            "me:hunter2@host/r",
            "https://token@host/o/r",
            "https://git:hunter2@host/r",
            "me:hunter2@https://host/o/r",
            "https://host/o/r?private_token=hunter2",
            "https://host/o/r#hunter2",
            "ghp_hunter2",
            "https://ghp_hunter2github.com/o/r",
            "GIT_TOKEN=",
            "GIT_TOKEN=hunter2",
            "GIT_TOKEN=ghp_123",
            "-chttp.extraHeader=",
            "-chttp.extraHeader=hunter2",
            "-chttp.extraHeader=AUTHORIZATION:basic",
            "git clone -chttp.extraHeader=hunter2",
            "git clone -c http.extraHeader=hunter2 owner/repo",
            "git clone -c http.extraHeader=hunter2 https://host/o/r",
            "GIT_TOKEN=hunter2 git clone https://host/o/r",
            "git clone  https://me:hunter2@host/r",
        ] {
            assert!(may_hold_secret(typed), "{typed}");
        }
    }

    #[test]
    fn an_address_is_read_as_a_person_has_it() {
        for (typed, address, name) in [
            ("owner/repo", "https://github.com/owner/repo.git", "repo"),
            ("owner/repo/", "https://github.com/owner/repo.git", "repo"),
            (
                " github.com/owner/repo ",
                "https://github.com/owner/repo.git",
                "repo",
            ),
            (
                "https://github.com/o/r/tree/main/src?tab=x#y",
                "https://github.com/o/r.git",
                "r",
            ),
            (
                "https://github.com/o/r/releases/tag/pkg@1.0",
                "https://github.com/o/r.git",
                "r",
            ),
            (
                "http://www.github.com/o/r",
                "https://github.com/o/r.git",
                "r",
            ),
            (
                "git clone https://github.com/o/r.git",
                "https://github.com/o/r.git",
                "r",
            ),
            ("git@github.com:o/r.git", "git@github.com:o/r.git", "r"),
            ("org-1@github.com:o/r.git", "org-1@github.com:o/r.git", "r"),
            ("name@host:r", "name@host:r", "r"),
            ("host:r/", "host:r", "r"),
            ("ssh://git@host:2222/o/r", "ssh://git@host:2222/o/r", "r"),
            ("ssh://[::1]/o/r", "ssh://[::1]/o/r", "r"),
            (
                "https://gitlab.com/a/b/c/-/tree/main",
                "https://gitlab.com/a/b/c",
                "c",
            ),
            (
                "https://gitlab.com/a/b/-/blob/main/@types/x",
                "https://gitlab.com/a/b",
                "b",
            ),
            (
                "https://tangled.org/@user/repo",
                "https://tangled.org/@user/repo",
                "repo",
            ),
            ("https://h/a/b?at=x@1", "https://h/a/b", "b"),
            ("https://h/a/b#x@1", "https://h/a/b", "b"),
            ("ssh://git@[::1]/@user/r", "ssh://git@[::1]/@user/r", "r"),
            (
                "https://git.example.test:8443/a/b",
                "https://git.example.test:8443/a/b",
                "b",
            ),
            (
                "https://name@bitbucket.org/o/r",
                "https://bitbucket.org/o/r",
                "r",
            ),
        ] {
            assert_eq!(
                read(typed),
                Ok((address.to_owned(), name.to_owned())),
                "{typed}"
            );
        }
    }

    #[test]
    fn anything_else_is_refused_without_repeating_it() {
        for (typed, refusal) in [
            ("", NOT_AN_ADDRESS),
            ("git clone", NOT_AN_ADDRESS),
            ("a b/c", NOT_AN_ADDRESS),
            ("repo", NOT_AN_ADDRESS),
            ("/x", NOT_AN_ADDRESS),
            ("../x", NOT_AN_ADDRESS),
            ("~/x", NOT_AN_ADDRESS),
            ("C:\\x", NOT_AN_ADDRESS),
            ("--upload-pack=x", NOT_AN_ADDRESS),
            ("host:-x", NOT_AN_ADDRESS),
            ("x@-host:y", NOT_AN_ADDRESS),
            ("ssh://-oProxyCommand=x/y", NOT_AN_ADDRESS),
            ("ssh://%2doProxyCommand=x/y", NOT_AN_ADDRESS),
            ("ssh://-x@host/y", NOT_AN_ADDRESS),
            ("https://github.com/owner", NOT_AN_ADDRESS),
            ("https://h/..", NOT_AN_ADDRESS),
            ("https://h/o/.git", NOT_AN_ADDRESS),
            ("https://h/o/.GIT", NOT_AN_ADDRESS),
            ("host:o/.Git", NOT_AN_ADDRESS),
            ("https:/github.com/o/r", NOT_AN_ADDRESS),
            ("HTTP:/github.com/o/r", NOT_AN_ADDRESS),
            ("ssh:/host/o/r", NOT_AN_ADDRESS),
            ("C:/x", NOT_AN_ADDRESS),
            ("git@host/o/r", NOT_AN_ADDRESS),
            ("ext::sh", NOT_ALLOWED),
            ("ext::sh -c x", NOT_AN_ADDRESS),
            ("file:///x", NOT_ALLOWED),
            ("git://h/x", NOT_ALLOWED),
            ("http://example.com/x", NOT_ALLOWED),
            ("https://u:p@h/x", HAS_LOGIN),
            ("ssh://u:p@h/x", HAS_LOGIN),
            ("u:p@h/x", HAS_LOGIN),
            ("token@github.com/o/r", HAS_LOGIN),
            ("https://token@github.com/o/r", HAS_LOGIN),
            ("https://u:123/w@host/x", HAS_LOGIN),
            ("https://u:443/w@host/x", HAS_LOGIN),
            ("https:///u:443/w@host/x", HAS_LOGIN),
            ("https://u:443/a/-/w@host/x", HAS_LOGIN),
            ("https://u:123/a?w@host/x", HAS_LOGIN),
            ("https://u:123/a#w@host/x", HAS_LOGIN),
            ("https://github.com:123/w@host/x", HAS_LOGIN),
            ("ssh://u:123/w@host/x", HAS_LOGIN),
            ("u:123/w@host/x", HAS_LOGIN),
            ("u:123/w@host:x", HAS_LOGIN),
            ("ghp_x@github.com:o/r", NOT_GITHUBS_USER),
            ("ghp_x@GitHub.com:o/r", NOT_GITHUBS_USER),
            ("ssh://ghp_x@github.com/o/r", NOT_GITHUBS_USER),
            ("ssh://name@GitHub.com/o/r", NOT_GITHUBS_USER),
            ("ssh://ghp_x@ssh.github.com:443/o/r", NOT_GITHUBS_USER),
            ("glpat-x@gitlab.com:o/r", HAS_LOGIN),
            ("ssh://github_pat_x@host/o/r", HAS_LOGIN),
        ] {
            assert_eq!(read(typed), Err(refusal), "{typed}");
        }
    }

    fn terminal() -> LaunchRecipe {
        LaunchRecipe {
            program: "/bin/bash".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        }
    }

    fn clone_of(typed: &str) -> LaunchRecipe {
        let Ok(source) = Source::parse(typed) else {
            panic!("an address: {typed}");
        };
        recipe(&source, "/srv/it's $(here)", terminal())
    }

    #[test]
    fn what_varies_stays_out_of_the_command() {
        let github = clone_of("private-owner/repo");
        let other = clone_of("ssh://git@private-host/o/r");
        assert_eq!(github.arguments, other.arguments);
        let printed = format!("{github:?}{other:?}");
        assert!(!printed.contains("private-"), "{printed}");
        assert!(!printed.contains("/srv"), "{printed}");
        // Git may still ask a person for a passphrase or another host's login.
        assert_eq!(
            github
                .environment
                .get("GIT_TERMINAL_PROMPT")
                .map(String::as_str),
            Some("0")
        );
        assert!(!other.environment.contains_key("GIT_TERMINAL_PROMPT"));
        // Empty and set, also once it was sent to the background service.
        let sent = serde_json::to_string(&github).unwrap();
        let sent: LaunchRecipe = serde_json::from_str(&sent).unwrap();
        assert_eq!(
            sent.environment.get("GIT_ASKPASS").map(String::as_str),
            Some("")
        );
        assert!(!other.environment.contains_key("GIT_ASKPASS"));
        for recipe in [github, other] {
            assert_eq!(recipe.environment["GIT_ALLOW_PROTOCOL"], "https:ssh");
        }
    }

    #[test]
    fn a_clone_is_told_from_every_other_terminal() {
        let recipe = clone_of("o/r");
        let saved = serde_json::to_string(&recipe).unwrap();
        let saved: LaunchRecipe = serde_json::from_str(&saved).unwrap();
        assert_eq!(folder(&saved), Some(Path::new("/srv/it's $(here)")));
        assert!(!crate::account::login::is_sign_in(&recipe));
        assert_eq!(crate::account::install::installs(&recipe), None);

        // Another host's prompt can be answered with a token by mistake.
        assert!(!crate::terminal::records_output(&recipe));
        assert!(crate::terminal::records_output(&terminal()));

        assert_eq!(folder(&terminal()), None);
        let install = crate::account::install::recipe(crate::agent::Provider::Claude, terminal());
        assert_eq!(folder(&install), None);
        assert!(crate::terminal::records_output(&install));
        // A shell started in the clone's terminal can inherit its variables.
        let mut shell = terminal();
        shell.environment = recipe.environment;
        assert_eq!(folder(&shell), None);
    }

    const TYPED: &str = "https://github.com/o/r";
    const CLONED_FROM: &str = "https://github.com/o/r.git";

    /// A `git` that knows a repository by files in its `.git`, and whose
    /// clone does as its environment says.
    const GIT: &str = r#"#!/bin/sh
case "$*" in
  --version) exit 0 ;;
  *"config --get remote.origin.url") read -r url < "${1#--git-dir=}/origin" && echo "$url" ;;
  *"rev-parse --git-path index") echo "${1#--git-dir=}/index" ;;
  *"rev-parse --verify --quiet HEAD") test -e "${1#--git-dir=}/commit" ;;
  "clone --progress -- "*)
    echo "cloning $4 into $5"
    if [ "$CLONE" = half ]; then /bin/mkdir -p "$5/.git"; fi
    [ "$CLONE" = works ] ;;
  *) exit 99 ;;
esac
"#;

    /// Runs what the terminal runs with a stand-in Git that does `clone`, or
    /// with none, and answers its exit, what it said, and what is in the
    /// folder afterwards.
    fn run(files: Option<&[(&str, &str)]>, clone: Option<&str>) -> (Option<i32>, String, usize) {
        let directory = tempfile::tempdir().unwrap();
        let tools = directory.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        std::os::unix::fs::symlink("/bin/ls", tools.join("ls")).unwrap();
        if clone.is_some() {
            // Written by another process, as a test forking beside this one
            // would hold it open for writing, and it couldn't be run.
            let written = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"umask 077; printf '%s' "$2" > "$1" && /bin/chmod 700 "$1""#,
                    "clone-fixture-git",
                ])
                .arg(tools.join("git"))
                .arg(GIT)
                .status()
                .unwrap();
            assert!(written.success());
        }
        let folder = directory.path().join("a folder's $(place)");
        for (name, text) in files.into_iter().flatten() {
            let file = folder.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        let Ok(source) = Source::parse(TYPED) else {
            panic!("an address");
        };
        let recipe = recipe(&source, folder.to_str().unwrap(), terminal());
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &script()])
            .env_clear()
            .envs(&recipe.environment)
            .env("PATH", &tools)
            .env("CLONE", clone.unwrap_or_default())
            .output()
            .unwrap();
        let left = std::fs::read_dir(&folder).map_or(0, Iterator::count);
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            left,
        )
    }

    #[test]
    fn what_is_already_in_the_folder_is_only_looked_at() {
        let origin = |url| (".git/origin", url);
        for (files, code, said) in [
            (
                vec![
                    origin("https://github.com/o/r.git\n"),
                    (".git/commit", ""),
                    (".git/index", ""),
                ],
                LOOK_FIRST,
                "It is already there.",
            ),
            // Git writes the index last, once every file is there.
            (
                vec![origin("https://github.com/o/r.git\n"), (".git/commit", "")],
                LOOK_FIRST,
                "was cut off, so files may be missing",
            ),
            (
                vec![origin("https://github.com/o/r.git\n")],
                1,
                "holds a copy with no commits",
            ),
            (
                vec![origin("https://secret@h/x\n"), (".git/commit", "")],
                1,
                "There is already a repository",
            ),
            (vec![("notes", "")], 1, "There are already files"),
        ] {
            let (exit, output, left) = run(Some(&files), Some("works"));
            assert_eq!(exit, Some(code), "{output}");
            assert!(output.contains(said), "{output}");
            assert!(!output.contains("cloning "), "{output}");
            assert!(!output.contains("secret"), "{output}");
            assert_eq!(left, 1);
        }
    }

    #[test]
    fn a_clone_ends_as_git_left_it() {
        let (exit, output, _) = run(None, Some("works"));
        assert_eq!(exit, Some(0), "{output}");
        assert!(
            output.contains(&format!("cloning {CLONED_FROM} into ")),
            "{output}"
        );
        assert!(!output.contains("gh auth login"), "{output}");

        let (exit, output, _) = run(None, Some("half"));
        assert_eq!(exit, Some(LOOK_FIRST), "{output}");
        assert!(output.contains("may be missing"), "{output}");

        let (exit, output, _) = run(None, Some("fails"));
        assert_eq!(exit, Some(1), "{output}");
        assert!(output.contains("gh auth login"), "{output}");

        let (exit, output, _) = run(None, None);
        assert_eq!(exit, Some(1), "{output}");
        assert!(output.contains("Git isn\u{2019}t installed"), "{output}");
    }
}
