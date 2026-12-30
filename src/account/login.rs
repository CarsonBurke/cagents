//! Coordination metadata for the provider-owned browser login. No login
//! output, callback request, or credential is retained here.

use crate::{
    agent::{Provider, antigravity},
    model::LaunchRecipe,
};

pub const BUSY: &str = "A Codex browser sign-in is already running. Finish or cancel it, or choose Use a code instead in Accounts.";
/// Said of a new account whose browser sign-in can't start.
pub const PORT_BUSY: &str = "Codex's browser sign-in is busy. Finish the other sign-in, or choose Use a code instead in Accounts.";
/// [`PORT_BUSY`] for an account that is already listed, which signs in with a
/// code from its own menu. Add account would only find it listed already.
pub const PORT_BUSY_AGAIN: &str = "Codex's browser sign-in is busy. Finish the other sign-in, or choose Sign in again with a code in the account's menu.";

/// How [`BUSY`], [`PORT_BUSY`] and [`PORT_BUSY_AGAIN`] begin, and began in
/// earlier versions, whose words a saved failure may still hold.
const SAID_BUSY: [&str; 3] = [
    "Codex's browser callback port (1455) is busy",
    "A Codex browser sign-in is already running",
    "Codex's browser sign-in is busy",
];

pub fn is_codex_browser(recipe: &LaunchRecipe) -> bool {
    std::path::Path::new(&recipe.program)
        .file_name()
        .is_some_and(|name| name == "codex")
        && recipe.arguments == ["login"]
}

/// How a provider's CLI signs in: through the browser by default, or, for
/// Codex, with a device code a reader can finish on another machine.
pub fn login_arguments(provider: Provider, device: bool) -> Option<&'static [&'static str]> {
    Some(match (provider, device) {
        (Provider::Claude, _) => &["auth", "login", "--claudeai"],
        (Provider::Codex, false) => &["login"],
        (Provider::Codex, true) => &["login", "--device-auth"],
        (Provider::Antigravity, _) => ANTIGRAVITY_LOGIN,
        // A device code shown in the terminal, approved in any browser.
        (Provider::Muse, _) => &["login"],
        (Provider::Omp, _) => return None,
    })
}

/// Antigravity's sign-in, which its ACP server offers a client to run in a
/// terminal: Google's, in the browser, after which `agy` exits. The account's
/// home is bound into it as an option (see [`crate::account::Account::bind_home`]).
const ANTIGRAVITY_LOGIN: &[&str] = &["acp", "--login", "--disable-telemetry"];

/// Whether `recipe` runs a provider's sign-in, using the standard CLI arguments.
pub fn is_sign_in(recipe: &LaunchRecipe) -> bool {
    sign_in_provider(recipe).is_some()
}

/// The provider whose login `recipe` runs, if it runs one: the command
/// [`login_arguments`] gives, or Claude's older `auth login`.
pub fn sign_in_provider(recipe: &LaunchRecipe) -> Option<Provider> {
    let (provider, arguments) = Provider::launched(recipe)?;
    // Antigravity's account is an option of the command itself, so the login
    // is the same command whichever account's home it names.
    let mut unbound;
    let mut arguments = arguments;
    if provider == Provider::Antigravity {
        unbound = arguments.to_vec();
        antigravity::bind_home(&mut unbound, None).ok()?;
        arguments = &unbound;
    }
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let login = [false, true]
        .into_iter()
        .filter_map(|device| login_arguments(provider, device))
        .any(|login| login == arguments.as_slice());
    (login || (provider == Provider::Claude && arguments == ["auth", "login"])).then_some(provider)
}

/// Probe by binding, never by talking to the occupant. Current Codex may send
/// /cancel to an existing server before falling back to another port; starting
/// it in that situation could interrupt somebody else's sign-in.
pub fn check_callback_port() -> Result<(), String> {
    check_port(1455)
}

fn check_port(port: u16) -> Result<(), String> {
    cagents_os::loopback::listen((std::net::Ipv4Addr::LOCALHOST, port).into())
        .map(drop)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                PORT_BUSY.to_owned()
            } else {
                format!("Codex's browser callback port could not be checked: {error}")
            }
        })
}

/// Only classify known port failures, and return a fixed explanation. The
/// terminal remains the CLI's output surface; no arbitrary output is saved.
pub fn callback_failed(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("address already in use")
        || text.contains("port 127.0.0.1:1455 is already in use")
        || text.contains("port 127.0.0.1:1457 is already in use")
        || SAID_BUSY
            .iter()
            .any(|said| text.contains(&said.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupied_callback_is_checked_without_contacting_its_owner() {
        for address in [
            std::net::Ipv4Addr::LOCALHOST,
            std::net::Ipv4Addr::UNSPECIFIED,
        ] {
            let listener = std::net::TcpListener::bind((address, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            assert_eq!(check_port(port), Err(PORT_BUSY.into()));
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
        // A free port probes clear. Port 0 asks for any free port: after
        // closing a listener, its port may already belong to another socket.
        assert_eq!(check_port(0), Ok(()));
    }

    #[test]
    fn only_browser_login_needs_the_callback_claim() {
        let mut recipe = LaunchRecipe::shell("/fixture".into()).unwrap();
        recipe.program = "/tools/codex".into();
        recipe.arguments = vec!["login".into()];
        assert!(is_codex_browser(&recipe));
        recipe.arguments.push("--device-auth".into());
        assert!(!is_codex_browser(&recipe));
        recipe.arguments = vec!["login".into(), "status".into()];
        assert!(!is_codex_browser(&recipe));
        assert!(callback_failed(
            "Error: Address already in use (os error 98)"
        ));
        assert!(callback_failed("Port 127.0.0.1:1457 is already in use"));
        for said in [
            BUSY,
            PORT_BUSY,
            PORT_BUSY_AGAIN,
            "Codex's browser callback port (1455) is busy. Finish the other sign-in, or choose ChatGPT (Codex) with a code.",
            "Codex's browser sign-in is busy. Finish the other sign-in, or choose ChatGPT (Codex) with a code.",
            "A Codex browser sign-in is already running. Finish or cancel it, or choose ChatGPT (Codex) with a code.",
        ] {
            assert!(callback_failed(said), "{said}");
        }
        assert!(!callback_failed(
            "Starting local login server on 127.0.0.1:1455"
        ));
        assert!(!callback_failed("Login was not completed"));
    }
}
