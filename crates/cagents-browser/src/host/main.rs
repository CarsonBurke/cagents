//! `cagents-browser`: the CEF browser host the UI starts for its CEF panes.
//!
//! The same executable is every Chromium subprocess: CEF starts it again with
//! `--type=renderer`, `--type=gpu-process` and so on, and those runs only call
//! `execute_process`. The browser process runs CEF's message loop on its main
//! thread. For each window it serves, one thread reads the requests and posts
//! each to that loop, and one writes events back in order. Everything that
//! touches CEF or the panes runs on the loop's thread.

mod client;
mod devtools;
mod downloads;
mod host;
mod import;
mod links;
mod pdf_fetch;
mod profiles;
mod relay;
mod render;
mod shm;
mod snapshot;
mod vk;

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use cagents_browser::{
    clients::ClientId,
    keyring::{self, PasswordStore},
    profile_state::ProfileState,
    protocol::{self as wire, Request},
    sandbox,
    transport::{self, Channel, Received},
};
use cef::{args::Args, *};

fn main() -> ExitCode {
    // Chromium starts its subprocesses with `--type`, so a lone
    // `--version`, `--help` or `--self-test` is a person's, or a release
    // check's. Answering any shows that the loader found libcef, which this
    // executable links.
    let mut arguments = std::env::args_os().skip(1);
    if let (Some(argument), None) = (arguments.next(), arguments.next()) {
        match argument.to_str() {
            Some("--version") => {
                println!("cagents-browser {}", version());
                return ExitCode::SUCCESS;
            }
            Some("--help") => {
                println!(
                    "cagents-browser {} ({})\n\n\
                     The browser host cagents starts for its CEF browser panes and page\n\
                     previews. It is started by cagents, not by hand.\n\n\
                     Options:\n  --version    Print the version\n  --help       Print this help\n  \
                     --self-test  Draw a page, to check the installation",
                    version(),
                    host::engine_version()
                );
                return ExitCode::SUCCESS;
            }
            // Before CEF, which this process never starts: the host it
            // starts does.
            Some("--self-test") => {
                return match cagents_browser::self_test::run() {
                    Ok(()) => {
                        println!("cagents-browser {} drew a page", version());
                        ExitCode::SUCCESS
                    }
                    Err(message) => {
                        eprintln!("cagents-browser: {message}");
                        ExitCode::FAILURE
                    }
                };
            }
            _ => {}
        }
    }
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let mut app = client::app();
    // A subprocess runs here until it exits. Nothing may start a thread
    // before this: the zygote forks.
    let subprocess = args
        .as_cmd_line()
        .is_some_and(|line| line.has_switch(Some(&CefString::from("type"))) == 1);
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if subprocess {
        return u8::try_from(code.max(0)).unwrap_or(1).into();
    }
    let channel = match take_channel() {
        Ok(channel) => channel,
        Err(message) => {
            eprintln!("cagents-browser: {message}");
            return ExitCode::FAILURE;
        }
    };
    // Before CEF starts: its command line asks for the pipe.
    let pipe = devtools::take_pipe();
    match start(&args, &mut app) {
        Ok(()) => match serve(channel, pipe) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cagents-browser: could not serve the UI: {error}");
                ExitCode::FAILURE
            }
        },
        Err(why) => {
            // Before Ready, the UI shows this as why the browser didn't start.
            let event = match why {
                NotStarted::ProfileInUse => {
                    eprintln!("cagents-browser: another browser host runs with this profile");
                    wire::Event::ProfileInUse
                }
                NotStarted::Failed(message) => {
                    eprintln!("cagents-browser: {message}");
                    wire::Event::Failed {
                        pane: None,
                        message,
                    }
                }
            };
            let _ = channel.send(&event.bounded(), &[]);
            ExitCode::FAILURE
        }
    }
}

/// Why the host never served the UI.
enum NotStarted {
    /// Another host runs with the profile, and Chromium handed over to it.
    ProfileInUse,
    Failed(String),
}

impl From<String> for NotStarted {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Starts CEF with the profile the UI named.
fn start(args: &Args, app: &mut App) -> Result<(), NotStarted> {
    let runtime = runtime_directory();
    let profile = std::env::var_os("CAGENTS_BROWSER_PROFILE")
        .map(PathBuf::from)
        .ok_or_else(|| "CAGENTS_BROWSER_PROFILE is unset".to_owned())?;
    create_private_directory(&profile)
        .map_err(|error| format!("create the profile {}: {error}", profile.display()))?;
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let path = |path: &Path| CefString::from(path.to_string_lossy().as_ref());
    // The snapshot host draws untrusted pages unasked, so it runs them in
    // Chromium's sandbox and keeps no profile on disk; without a sandbox
    // it doesn't start. Panes run theirs in it wherever it can run, and
    // tell the person when it can't.
    let snapshots = snapshot::role();
    let unsandboxed = if snapshots {
        if let Some(why) = sandbox::refused() {
            return Err(format!(
                "page previews need Chromium's sandbox, which can't run here: {}",
                why.describe()
            )
            .into());
        }
        None
    } else {
        sandbox::unavailable()
    };
    // The snapshot host keeps nothing on disk, so the built-in key does.
    if !snapshots {
        let (store, offer, basic_notice) = password_store(&profile);
        client::set_password_store(store);
        import::set_profile(profile.clone(), store, offer, basic_notice);
    }
    if let Some(why) = unsandboxed {
        eprintln!(
            "cagents-browser: running pages outside Chromium's sandbox: {}",
            why.describe()
        );
    }
    let settings = Settings {
        no_sandbox: i32::from(unsandboxed.is_some()),
        windowless_rendering_enabled: 1,
        browser_subprocess_path: path(&executable),
        resources_dir_path: path(&runtime),
        locales_dir_path: path(&runtime.join("locales")),
        root_cache_path: path(&profile),
        cache_path: if snapshots {
            CefString::default()
        } else {
            path(&profile.join("Default"))
        },
        // The UI restores its panes across launches, as a browser restoring
        // its last session does, so their session cookies, imported
        // sign-ins among them, last as long.
        persist_session_cookies: i32::from(!snapshots),
        log_file: path(&profile.join("cef.log")),
        log_severity: LogSeverity::WARNING,
        background_color: 0xffff_ffff,
        ..Default::default()
    };
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(app),
        std::ptr::null_mut(),
    ) != 1
    {
        const PROFILE_IN_USE: i32 =
            sys::cef_resultcode_t::CEF_RESULT_CODE_NORMAL_EXIT_PROCESS_NOTIFIED as i32;
        return Err(match get_exit_code() {
            PROFILE_IN_USE => NotStarted::ProfileInUse,
            code => NotStarted::Failed(format!(
                "CEF failed to initialize (code {code}); see cef.log in the profile"
            )),
        });
    }
    if snapshots {
        snapshot::start()?;
    } else {
        let notify = remember_sandbox(&profile, unsandboxed);
        host::set_sandbox(match unsandboxed {
            None => wire::Sandbox::On,
            Some(why) => wire::Sandbox::Off { why, notify },
        });
    }
    if !snapshots {
        // Those of an earlier run that ended without clearing them.
        host::clear_exceptions();
    }
    Ok(())
}

/// Serves the UI at the other end of `channel` until it closes its end, then
/// ends CEF.
fn serve(channel: Channel, pipe: Option<devtools::Pipe>) -> std::io::Result<()> {
    if let Some(pipe) = pipe {
        devtools::start_relay(pipe);
    }
    let joined = if snapshot::role() {
        links::join(channel, read_snapshot_requests)
    } else {
        links::join(channel, read_requests)
    };
    if joined.is_ok() {
        run_message_loop();
        host::stop();
    }
    devtools::stop_relay();
    shutdown();
    links::finish();
    joined.map(drop)
}

/// The store the person's profile keeps its cookie key in this launch, as
/// [`keyring::choose`] decides, whether the person should be offered an
/// import of their sign-ins, and whether to tell them once that cookies are
/// stored without the system keyring.
fn password_store(profile: &Path) -> (PasswordStore, Option<wire::ImportOffer>, bool) {
    let mut state = ProfileState::load(profile);
    let before = state.clone();
    let kde = keyring::kde_desktop();
    let probe = keyring::detect(kde, state.password_store, keyring::DEADLINE);
    let choice = keyring::choose(state.password_store, probe, kde);
    if choice.pin.is_some_and(|pin| pin != choice.store) {
        eprintln!(
            "cagents-browser: the profile's keyring, {}, can't be used now; cookies stored under it can't be read until it can",
            state.password_store.map_or("none", PasswordStore::switch),
        );
    }
    let offer = state.choose(choice);
    let basic_notice = state.basic_keyring(choice.store);
    if state != before
        && let Err(error) = state.save(profile)
    {
        eprintln!("cagents-browser: could not save the profile's state: {error}");
    }
    (choice.store, offer, basic_notice)
}

/// Records in the profile whether its pages run sandboxed this launch,
/// returning whether the person should be told that they don't.
fn remember_sandbox(profile: &Path, unsandboxed: Option<wire::Unsandboxed>) -> bool {
    let mut state = ProfileState::load(profile);
    let before = state.clone();
    let notify = state.unsandboxed(unsandboxed);
    if state != before
        && let Err(error) = state.save(profile)
    {
        eprintln!("cagents-browser: could not record the sandbox's state in the profile: {error}");
    }
    notify
}

/// The host's end of the socket pair, set to close on exec at once so no
/// Chromium subprocess inherits it: the UI learns that the host is gone
/// when this end closes.
fn take_channel() -> Result<Channel, String> {
    let number: i32 = std::env::var(wire::SOCKET_ENV)
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("{} does not name a socket", wire::SOCKET_ENV))?;
    // SAFETY: nothing in this process has opened a socket yet: in the
    // browser process `execute_process` returns without starting CEF, and
    // this is the only thread. So a seqpacket socket at this number was
    // inherited and has no owner, and nothing can close it meanwhile.
    let channel = unsafe { Channel::inherited(number) }
        .map_err(|error| format!("{}: {error}", wire::SOCKET_ENV))?;
    rustix::io::fcntl_setfd(&channel, rustix::io::FdFlags::CLOEXEC)
        .map_err(|error| format!("mark the socket close-on-exec: {error}"))?;
    // SAFETY: removing a variable before any thread but this one exists.
    unsafe { std::env::remove_var(wire::SOCKET_ENV) };
    Ok(channel)
}

/// Creates `directory`, and the directories above it, readable only by this
/// user, and makes it so if it already exists: it holds cookies and
/// history, whoever started the host.
fn create_private_directory(directory: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
}

/// The version of the release this host ships in, with the build metadata
/// the other executables state, so the release checks can hold the matched
/// set to one build.
fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        cagents_build_meta::stated_version::resolve(
            env!("CARGO_PKG_VERSION"),
            option_env!("CAGENTS_BUILD_METADATA"),
            option_env!("CAGENTS_CHECKOUT_METADATA"),
        )
    })
}

/// Where CEF's resources and locales are: beside the executable in a package,
/// or, for a development build, the distribution directory it linked.
fn runtime_directory() -> PathBuf {
    if let Some(directory) = std::env::var_os("CAGENTS_CEF_RUNTIME") {
        return PathBuf::from(directory);
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|executable| executable.parent().map(Path::to_path_buf));
    match option_env!("CAGENTS_CEF_DIR") {
        Some(linked) => beside
            .filter(|directory| directory.join("libcef.so").is_file())
            .unwrap_or_else(|| PathBuf::from(linked)),
        // A release build records no build-host directory (see build.rs):
        // its loader found libcef only beside it, so the rest is there too.
        None => beside.unwrap_or_default(),
    }
}

/// The request with the text it carries in a memfd, if it does, or with
/// the cookies it carries set aside.
fn with_attachment(client: ClientId, received: Received<Request>) -> Option<Request> {
    let Received {
        mut message,
        mut fds,
    } = received;
    if message == Request::Relay {
        devtools::link(client, fds.pop());
        return None;
    }
    // An import's cookies are read here, off the message loop, and kept
    // apart from the request, which never holds a value.
    if let Request::ImportCookies { job } = message {
        import::receive(client, job, fds.first());
        return Some(message);
    }
    let Some(fd) = fds.first() else {
        return Some(message);
    };
    let open = matches!(message, Request::Open { .. });
    match &mut message {
        Request::Open { url, .. } | Request::Navigate { url, .. } if url.is_empty() => {
            match transport::attached_text(fd, wire::MAX_ATTACHED_URL) {
                Ok(attached) => *url = attached,
                Err(error) => {
                    eprintln!("cagents-browser: could not read a long address: {error}");
                    // The pane still opens, on nothing.
                    if !open {
                        return None;
                    }
                    *url = "about:blank".into();
                }
            }
        }
        Request::Paste { text, .. } if text.as_deref() == Some("") => {
            // Unread, the paste still ends, with nothing.
            *text = transport::attached_text(fd, wire::MAX_CLIPBOARD_TEXT)
                .inspect_err(|error| {
                    eprintln!("cagents-browser: could not read the pasted text: {error}");
                })
                .ok();
        }
        Request::DropFiles { paths, .. } if paths.is_empty() => {
            match transport::attached_text(fd, wire::MAX_CLIPBOARD_TEXT) {
                Ok(attached) => *paths = attached,
                Err(error) => {
                    eprintln!("cagents-browser: could not read the dropped files: {error}");
                    return None;
                }
            }
        }
        _ => {}
    }
    Some(message)
}

/// Hands each of `client`'s requests to the message loop, and the end of the
/// stream as its leaving.
fn read_requests(client: ClientId, channel: &Channel) {
    loop {
        match channel.recv::<Request>() {
            Ok(Some(received)) => {
                if let Some(request) = with_attachment(client, received) {
                    host::post(client, Some(request));
                }
            }
            Ok(None) => break,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                eprintln!("cagents-browser: ignored a malformed request: {error}");
            }
            Err(error) => {
                eprintln!("cagents-browser: the UI's socket failed: {error}");
                break;
            }
        }
    }
    host::post(client, None);
}

/// Hands each request to the snapshot host's loop, with the page a
/// snapshot carries.
fn read_snapshot_requests(_client: ClientId, channel: &Channel) {
    loop {
        match channel.recv::<Request>() {
            Ok(Some(Received { message, fds })) => {
                let page = match (&message, fds.first()) {
                    (Request::Snapshot { .. }, Some(fd)) => {
                        transport::attached_bytes(fd, wire::MAX_SNAPSHOT_PAGE)
                            .inspect_err(|error| {
                                eprintln!("cagents-browser: could not read a page: {error}");
                            })
                            .ok()
                    }
                    _ => None,
                };
                snapshot::post(Some(message), page);
            }
            Ok(None) => break,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                eprintln!("cagents-browser: ignored a malformed request: {error}");
            }
            Err(error) => {
                eprintln!("cagents-browser: the UI's socket failed: {error}");
                break;
            }
        }
    }
    snapshot::post(None, None);
}
