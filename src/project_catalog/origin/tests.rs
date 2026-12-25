use super::*;

fn ssh(hostname: &str, port: u16, user: &str) -> SshHost {
    SshHost {
        hostname: hostname.into(),
        port,
        user: user.into(),
    }
}

/// `url`'s identity where the SSH configuration is empty: an address leads
/// to the host it names, as its user or else as the person's own.
fn identity(url: &str) -> Result<OriginIdentity, Unproven> {
    let url = FetchUrl::parse(url)?;
    let host = match &url.route {
        Route::Https { .. } => None,
        Route::Ssh { host, port, as_git } => Some(ssh(
            host,
            port.unwrap_or(22),
            if *as_git { "git" } else { "person" },
        )),
    };
    url.identity(host.as_ref())
}

fn resolved(url: &str, host: &SshHost) -> Result<OriginIdentity, Unproven> {
    FetchUrl::parse(url)?.identity(Some(host))
}

fn at(forge: Forge, path: &str) -> Result<OriginIdentity, Unproven> {
    Ok(OriginIdentity {
        forge,
        path: RepositoryPath::parse(path).unwrap(),
    })
}

#[test]
fn every_way_to_write_one_address_is_one_repository() {
    for url in [
        "https://github.com/acme/app",
        "https://github.com/acme/app.git",
        "https://github.com/acme/app/",
        "https://github.com/acme/app.git/",
        "https://github.com:443/acme/app.git",
        "https://person@github.com/acme/app.git",
        "https://GitHub.com/Acme/App.git",
        "git@github.com:acme/app.git",
        "git@github.com:/acme/app.git",
        "git@github.com:Acme/App",
        "ssh://git@github.com/acme/app.git",
        "ssh://git@github.com:22/acme/app.git",
        "ssh://git@ssh.github.com:443/acme/app.git",
    ] {
        assert_eq!(identity(url), at(Forge::GitHub, "acme/app"), "{url}");
    }
}

#[test]
fn each_listed_forge_is_its_own() {
    for (host, forge) in [
        ("github.com", Forge::GitHub),
        ("gitlab.com", Forge::GitLab),
        ("codeberg.org", Forge::Codeberg),
        ("bitbucket.org", Forge::Bitbucket),
    ] {
        for url in [
            format!("https://{host}/acme/app.git"),
            format!("git@{host}:acme/app.git"),
        ] {
            assert_eq!(identity(&url), at(forge, "acme/app"), "{url}");
        }
    }
}

#[test]
fn two_users_on_one_ssh_host_are_two_repositories() {
    for url in [
        "alice@host.example:work/app",
        "bob@host.example:work/app",
        "ssh://alice@host.example/work/app",
        // Not even on a forge, which has only the user `git`.
        "alice@github.com:work/app",
        "GIT@github.com:work/app",
        "git:secret@github.com:work/app",
    ] {
        assert!(identity(url).is_err(), "{url}");
    }
    assert_eq!(
        identity("alice@github.com:work/app"),
        Err(Unproven::SshUser)
    );
    // An address without a user goes by the configuration.
    assert_eq!(identity("github.com:work/app"), Err(Unproven::SshUser));
    assert_eq!(
        resolved("github.com:work/app", &ssh("github.com", 22, "git")),
        at(Forge::GitHub, "work/app")
    );
}

#[test]
fn an_address_only_some_computers_understand_is_no_identity() {
    for host in [
        "localhost",
        "127.0.0.1",
        "10.0.0.5",
        "192.168.1.20",
        "172.16.3.4",
        "169.254.1.1",
        "100.64.0.7",
        "nas",
        "nas.local",
        "git.lan",
        "git.example.com",
        // Names that only look like a forge's.
        "github.com.",
        "www.github.com",
        "github.com.example.com",
        "notgithub.com",
        "github.co",
    ] {
        for url in [
            format!("https://{host}/me/app.git"),
            format!("git@{host}:me/app.git"),
            format!("ssh://git@{host}/me/app.git"),
        ] {
            assert_eq!(identity(&url), Err(Unproven::Host), "{url}");
        }
    }
    for url in [
        "https://[::1]/me/app.git",
        "ssh://git@[::1]/me/app.git",
        "[git@github.com]:me/app.git",
    ] {
        assert_eq!(identity(url), Err(Unproven::Malformed), "{url}");
    }
}

#[test]
fn an_ssh_alias_is_where_its_computer_says_it_leads() {
    let alias = "work:acme/app.git";
    assert_eq!(
        resolved(alias, &ssh("github.com", 22, "git")),
        at(Forge::GitHub, "acme/app")
    );
    assert_eq!(
        resolved(alias, &ssh("GitHub.com", 22, "git")),
        at(Forge::GitHub, "acme/app")
    );
    assert_eq!(
        resolved(alias, &ssh("git.example.com", 22, "git")),
        Err(Unproven::Host)
    );
    // A computer can send even a forge's own name elsewhere.
    let forge = "git@github.com:acme/app.git";
    assert_eq!(
        resolved(forge, &ssh("mirror.example.com", 22, "git")),
        Err(Unproven::Host)
    );
    // Without an answer from SSH nothing is assumed of it.
    for url in [alias, forge] {
        assert_eq!(
            FetchUrl::parse(url).unwrap().identity(None),
            Err(Unproven::Unresolved {
                path: RepositoryPath::parse("acme/app").unwrap()
            })
        );
    }
    // The SSH configuration says nothing about HTTPS.
    assert_eq!(
        resolved(
            "https://github.com/acme/app",
            &ssh("mirror.example.com", 22, "git")
        ),
        at(Forge::GitHub, "acme/app")
    );
}

#[test]
fn ssh_is_asked_about_the_address_and_given_no_options_by_it() {
    type Arguments = Result<Option<Vec<String>>, Unproven>;
    fn arguments(url: &str) -> Arguments {
        FetchUrl::parse(url).map(|url| url.ssh_arguments())
    }
    fn asked(words: &[&str]) -> Arguments {
        Ok(Some(words.iter().map(|word| (*word).to_owned()).collect()))
    }
    assert_eq!(arguments("work:acme/app"), asked(&["-G", "--", "work"]));
    assert_eq!(
        arguments("ssh://git@work:2222/acme/app"),
        asked(&["-G", "-l", "git", "-p", "2222", "--", "work"])
    );
    assert_eq!(arguments("https://github.com/acme/app"), Ok(None));
    assert_eq!(
        arguments("ssh://-oProxyCommand=x/acme/app"),
        Err(Unproven::Malformed)
    );
    assert_eq!(
        arguments("-oProxyCommand=x:acme/app"),
        Err(Unproven::Malformed)
    );
}

#[test]
fn ssh_configuration_is_read_as_printed() {
    let printed = "host work\nuser git\nhostname github.com\nport 22\nhostkeyalias none\n";
    assert_eq!(
        SshHost::from_configuration(printed),
        Some(ssh("github.com", 22, "git"))
    );
    for incomplete in ["", "hostname github.com\nuser git\n", "hostname\nport 22\n"] {
        assert_eq!(SshHost::from_configuration(incomplete), None);
    }
}

#[test]
fn a_proxy_or_another_hosts_key_leaves_open_who_answers() {
    let printed = "user git\nhostname github.com\nport 22\nproxyusefdpass no\n";
    let direct = Some(ssh("github.com", 22, "git"));
    assert_eq!(SshHost::from_configuration(printed), direct);
    for set in [
        "proxycommand nc mirror.example.com 22",
        "proxyjump bastion",
        "hostkeyalias mirror.example.com",
    ] {
        let printed = format!("{printed}{set}\n");
        assert_eq!(SshHost::from_configuration(&printed), None, "{set}");
    }
    // `none` turns a proxy off that another part of the configuration sets.
    let off = format!("{printed}proxycommand none\nproxyjump none\n");
    assert_eq!(SshHost::from_configuration(&off), direct);
}

#[test]
fn another_port_is_another_server() {
    for url in [
        "https://github.com:8443/acme/app",
        "https://github.com:22/acme/app",
        "ssh://git@github.com:443/acme/app",
        "ssh://git@github.com:2222/acme/app",
        "ssh://git@ssh.github.com/acme/app",
    ] {
        assert_eq!(identity(url), Err(Unproven::Port), "{url}");
    }
    // The port can come from the configuration alone.
    assert_eq!(
        resolved("git@github.com:acme/app", &ssh("github.com", 2222, "git")),
        Err(Unproven::Port)
    );
    for url in [
        "https://github.com:/acme/app",
        "https://github.com:+443/acme/app",
        "https://github.com:99999/acme/app",
        "https://github.com:443:443/acme/app",
    ] {
        assert!(identity(url).is_err(), "{url}");
    }
    // What looks like a port after a bare host is a folder there.
    assert_eq!(identity("git@github.com:443/acme/app"), Err(Unproven::Path));
}

#[test]
fn only_gitlab_has_groups_in_groups() {
    assert_eq!(
        identity("https://gitlab.com/Acme/tools/app.git"),
        at(Forge::GitLab, "acme/tools/app")
    );
    assert_ne!(
        identity("https://gitlab.com/acme/tools/app"),
        identity("https://gitlab.com/acme/app")
    );
    for url in [
        "https://github.com/acme/tools/app",
        "https://codeberg.org/acme/tools/app",
        "https://bitbucket.org/acme/tools/app",
        "https://github.com/acme",
        "https://gitlab.com/acme",
    ] {
        assert_eq!(identity(url), Err(Unproven::Path), "{url}");
    }
}

#[test]
fn a_path_a_server_could_read_another_way_is_no_identity() {
    for url in [
        "https://github.com/",
        "https://github.com//acme/app",
        "https://github.com/acme//app",
        "https://github.com/acme/../other/app",
        "https://github.com/acme/..",
        "https://github.com/acme/.git",
        "https://github.com/acme/app.git.git",
        "https://github.com/acme/app.GIT",
        "https://github.com/acme/app%2e",
        "https://gitlab.com/acme/~person/app",
        "ssh://git@github.com//acme/app",
    ] {
        assert_eq!(identity(url), Err(Unproven::Path), "{url}");
    }
    // A repository's wiki is a repository of its own.
    assert_ne!(
        identity("https://github.com/acme/app.wiki.git"),
        identity("https://github.com/acme/app.git")
    );
}

#[test]
fn a_host_two_readers_would_disagree_on_is_no_identity() {
    for url in [
        "https://evil.example?@github.com/acme/app",
        "https://evil.example#@github.com/acme/app",
        "https://evil.example\\@github.com/acme/app",
        "https://a@evil.example@github.com/acme/app",
        "https://github.com/acme/app\n",
        " https://github.com/acme/app",
        "https://github.com",
        "https:///acme/app",
        "https://gith\u{fc}b.com/acme/app",
    ] {
        assert_eq!(identity(url), Err(Unproven::Malformed), "{url}");
    }
    let long = format!("https://github.com/acme/{}", "a".repeat(MAX_URL_BYTES));
    assert_eq!(identity(&long), Err(Unproven::Malformed));
}

#[test]
fn folders_and_unproven_protocols_are_no_identity() {
    for url in [
        "",
        "/srv/git/app.git",
        "../app",
        "./github.com:acme/app",
        "file:///srv/git/app.git",
        "http://github.com/acme/app",
        "git://github.com/acme/app",
        "git+ssh://git@github.com/acme/app",
        "HTTPS://github.com/acme/app",
        "ext::https://github.com/acme/app",
    ] {
        assert_eq!(identity(url), Err(Unproven::Protocol), "{url}");
    }
}

#[test]
fn a_rewritten_address_is_judged_by_where_git_goes() {
    // With `url.git@github.com:.insteadOf = gh:`, the configured address is
    // `gh:acme/app` and Git fetches from the second.
    assert!(identity("gh:acme/app").is_err());
    assert_eq!(
        identity("git@github.com:acme/app"),
        at(Forge::GitHub, "acme/app")
    );
    // With `url.https://mirror.example/.insteadOf = https://github.com/`,
    // the configured address would match and Git never goes there.
    assert_eq!(
        identity("https://mirror.example/acme/app"),
        Err(Unproven::Host)
    );
}

#[test]
fn credentials_in_an_address_are_never_kept() {
    for url in [
        "https://s3cret@github.com/acme/app",
        "https://person:s3cret@github.com/acme/app",
        "https://person:s3cret@git.example.com/acme/app",
    ] {
        let parsed = FetchUrl::parse(url).unwrap();
        assert!(!format!("{parsed:?}").contains("s3cret"));
        assert!(!format!("{:?}", parsed.identity(None)).contains("s3cret"));
    }
    assert_eq!(
        FetchUrl::parse("https://s3cret@github.com/acme/app"),
        FetchUrl::parse("https://github.com/acme/app")
    );
    for refused in [
        "https://person:s3cret@github.com:x/acme/app",
        "ssh://person:s3cret@github.com/acme/app",
    ] {
        assert!(!format!("{:?}", FetchUrl::parse(refused)).contains("s3cret"));
    }
}

#[test]
fn a_fork_is_not_its_parent_and_a_renamed_repository_is_not_its_old_name() {
    let parent = identity("https://github.com/acme/app");
    // `upstream` may name the parent; only `origin` is ever asked about.
    assert_ne!(identity("https://github.com/person/app"), parent);
    assert_ne!(identity("https://github.com/acme/application"), parent);
    // The same path on another forge is a mirror at best.
    assert_ne!(identity("https://gitlab.com/acme/app"), parent);
}

/// Whatever the configured address was, the one made of its identity leads to
/// the same repository and carries nothing else.
#[test]
fn the_address_of_an_identity_is_read_as_it_again() {
    for (url, address) in [
        (
            "https://person:s3cret@github.com/Acme/App.git",
            "https://github.com/acme/app",
        ),
        (
            "git@gitlab.com:group/part/app.git",
            "https://gitlab.com/group/part/app",
        ),
        (
            "ssh://git@codeberg.org/acme/app",
            "https://codeberg.org/acme/app",
        ),
        (
            "https://bitbucket.org/acme/app",
            "https://bitbucket.org/acme/app",
        ),
    ] {
        let known = identity(url).unwrap();
        assert_eq!(known.address(), address);
        assert_eq!(identity(address), Ok(known));
    }
}

/// Every spelling of one path is one, so that a second clone is noticed by
/// whichever it uses.
#[test]
fn a_repository_path_has_one_spelling() {
    let app = RepositoryPath::parse("acme/app").unwrap();
    for path in ["Acme/App", "acme/app.git", "acme/app/", "ACME/app.git/"] {
        assert_eq!(RepositoryPath::parse(path), Ok(app.clone()), "{path}");
    }
    for path in ["", "acme//app", "../app", "acme/app.git.git", "acme/a b"] {
        assert_eq!(RepositoryPath::parse(path), Err(Unproven::Path), "{path}");
    }
}
