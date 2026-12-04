//! Coordination metadata for the provider-owned browser login. No login
//! output, callback request, or credential is retained here.

use crate::{agent::Provider, model::LaunchRecipe};

pub const BUSY: &str = "A Codex browser sign-in is already running. Finish or cancel it, or choose ChatGPT (Codex) with a code.";
pub const PORT_BUSY: &str = "Codex's browser callback port (1455) is busy. Finish the other sign-in, or choose ChatGPT (Codex) with a code.";

/// The provider's interactive sign-in command. Codex uses a device code
/// when the terminal and browser may be on different computers.
pub fn arguments(provider: Provider, device: bool) -> Option<&'static [&'static str]> {
    Some(match (provider, device) {
        (Provider::Claude, _) => &["auth", "login", "--claudeai"],
        (Provider::Codex, false) => &["login"],
        (Provider::Codex, true) => &["login", "--device-auth"],
        (Provider::Antigravity, _) => &["acp", "--login", "--disable-telemetry"],
        (Provider::Muse, _) => &["login"],
        (Provider::Omp, _) => return None,
    })
}

pub fn provider(recipe: &LaunchRecipe) -> Option<Provider> {
    let (provider, bound) = Provider::launched(recipe)?;
    let mut unbound;
    let command = if provider == Provider::Antigravity {
        unbound = bound.to_vec();
        crate::agent::antigravity::bind_home(&mut unbound, None).ok()?;
        unbound.as_slice()
    } else {
        bound
    };
    let login = [false, true]
        .into_iter()
        .filter_map(|device| arguments(provider, device))
        .any(|login| command.iter().map(String::as_str).eq(login.iter().copied()));
    (login || (provider == Provider::Claude && command == ["auth", "login"])).then_some(provider)
}

pub fn is_codex_browser(recipe: &LaunchRecipe) -> bool {
    std::path::Path::new(&recipe.program)
        .file_name()
        .is_some_and(|name| name == "codex")
        && recipe.arguments == ["login"]
}

/// Probe by binding, never by talking to the occupant. Current Codex may send
/// /cancel to an existing server before falling back to another port; starting
/// it in that situation could interrupt somebody else's sign-in.
pub fn check_callback_port() -> Result<(), String> {
    check_port(1455)
}

fn check_port(port: u16) -> Result<(), String> {
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .map(drop)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                PORT_BUSY.to_owned()
            } else {
                format!("Codex's browser callback port could not be checked: {error}. Choose ChatGPT (Codex) with a code.")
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
        || text.contains(&PORT_BUSY.to_ascii_lowercase())
        || text.contains(&BUSY.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupied_callback_is_checked_without_contacting_its_owner() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(check_port(port), Err(PORT_BUSY.into()));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        // A free port probes clear. Port 0 asks for any free port: after
        // closing `listener`, its port may already belong to another socket.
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
        assert!(!callback_failed(
            "Starting local login server on 127.0.0.1:1455"
        ));
        assert!(!callback_failed("Login was not completed"));
    }
}
