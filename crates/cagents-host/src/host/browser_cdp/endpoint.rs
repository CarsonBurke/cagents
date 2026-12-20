//! The loopback WebSocket endpoint agents' CDP clients connect to.
//!
//! `cagents browser endpoint` mints a URL holding a one-use token. The token
//! admits one handshake within [`TOKEN_LIFETIME`]; the connection then lasts
//! as long as it stays open. A URL copied into a transcript, which other
//! sessions can read, is spent or expired by the time anyone reads it.
//!
//! The handshake is refused when it carries an `Origin`, which every web
//! page's WebSocket sends, so no page the person visits can connect, and
//! when its `Host` is not the loopback address and port, which closes DNS
//! rebinding. Nothing is served besides the WebSocket: no `/json` routes.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use tungstenite::handshake::server::{ErrorResponse, Request, Response};

use crate::agent_execution::Lineage;

/// How long a minted URL admits its one handshake.
pub(in crate::host) const TOKEN_LIFETIME: Duration = Duration::from_secs(60);

/// Unspent tokens one caller may hold at once. Minting past it expires the
/// oldest, so a loop minting URLs it never uses holds a bounded set.
const UNSPENT_PER_CALLER: usize = 16;

/// The path every URL shares; the token follows it.
const PATH: &str = "/devtools/browser/";

/// Whose pages a connection reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::host) enum Grant {
    /// The pages an agent lineage controls, in its own profile, for the
    /// lineage's session that minted it, beside whose pane new pages open
    /// and from whose working directory files may be given. `None` once
    /// that session had closed.
    Lineage {
        lineage: Lineage,
        session: Option<crate::model::TerminalId>,
        /// Present when the person explicitly approved driving browser panes
        /// outside this session's sandbox. One-use token -> at most one
        /// connection; revoked when the session ends or the connection closes.
        approval: Option<uuid::Uuid>,
    },
    /// Every page, for the person's own CLI.
    Person,
}

/// A 256-bit token, rendered as 64 hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::host) struct Token([u8; 32]);

impl Token {
    fn random() -> Result<Self, String> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|error| format!("draw a token: {error}"))?;
        Ok(Self(bytes))
    }

    fn parse(text: &str) -> Option<Self> {
        if text.len() != 64 {
            return None;
        }
        let mut bytes = [0; 32];
        for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
            let pair = std::str::from_utf8(pair).ok()?;
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(Self(bytes))
    }
}

impl std::fmt::Display for Token {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Token(..)")
    }
}

/// The unspent tokens and whom each admits.
#[derive(Default)]
pub(in crate::host) struct Tokens {
    unspent: HashMap<Token, (Grant, Instant)>,
}

impl Tokens {
    /// Mints a token admitting one connection for `grant` until `now` plus
    /// [`TOKEN_LIFETIME`].
    pub(in crate::host) fn mint(&mut self, grant: Grant, now: Instant) -> Result<Token, String> {
        self.unspent
            .retain(|_, (_, minted)| now.duration_since(*minted) < TOKEN_LIFETIME);
        let same_caller = |a: &Grant, b: &Grant| match (a, b) {
            (
                Grant::Lineage {
                    lineage: la,
                    session: sa,
                    ..
                },
                Grant::Lineage {
                    lineage: lb,
                    session: sb,
                    ..
                },
            ) => la == lb && sa == sb,
            (Grant::Person, Grant::Person) => true,
            _ => false,
        };
        let mut held: Vec<_> = self
            .unspent
            .iter()
            .filter(|(_, (holder, _))| same_caller(holder, &grant))
            .map(|(token, (_, minted))| (*minted, *token))
            .collect();
        if held.len() >= UNSPENT_PER_CALLER {
            held.sort_unstable_by_key(|(minted, _)| *minted);
            for (_, token) in &held[..=held.len() - UNSPENT_PER_CALLER] {
                self.unspent.remove(token);
            }
        }
        let token = Token::random()?;
        self.unspent.insert(token, (grant, now));
        Ok(token)
    }

    /// Spends `token`, answering whom it admits, or `None` when it was
    /// never minted, was spent or has expired.
    pub(in crate::host) fn redeem(&mut self, token: Token, now: Instant) -> Option<Grant> {
        let (grant, minted) = self.unspent.remove(&token)?;
        (now.duration_since(minted) < TOKEN_LIFETIME).then_some(grant)
    }

    /// The lineages that hold unspent tokens.
    pub(in crate::host) fn lineages(&self) -> Vec<Lineage> {
        let mut lineages: Vec<Lineage> = self
            .unspent
            .values()
            .filter_map(|(grant, _)| match grant {
                Grant::Lineage { lineage, .. } => Some(*lineage),
                Grant::Person => None,
            })
            .collect();
        lineages.sort_unstable();
        lineages.dedup();
        lineages
    }

    /// Grants currently holding an unexpired unspent token.
    pub(in crate::host) fn unspent_grants(&self, now: Instant) -> std::collections::HashSet<Grant> {
        self.unspent
            .values()
            .filter(|(_, minted)| now.duration_since(*minted) < TOKEN_LIFETIME)
            .map(|(grant, _)| *grant)
            .collect()
    }

    /// Expires every unspent token of `lineage`, when it ends.
    pub(in crate::host) fn revoke(&mut self, lineage: Lineage) {
        self.unspent
            .retain(|_, (grant, _)| !matches!(grant, Grant::Lineage { lineage: held, .. } if *held == lineage));
    }
}

/// The URL a client connects to with `token`.
pub(in crate::host) fn url(port: u16, token: Token) -> String {
    format!("ws://127.0.0.1:{port}{PATH}{token}")
}

/// Why a handshake was refused, as the HTTP answer says it.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::host) enum Refusal {
    /// A web page, or a request through another host name.
    Forbidden(&'static str),
    /// Not an endpoint URL.
    NotFound,
    /// A token never minted, already spent or expired.
    Gone,
}

pub(in crate::host) const SPENT: &str =
    "This endpoint was already used or has expired; run `cagents browser endpoint` again";

impl Refusal {
    pub(in crate::host) fn response(&self) -> ErrorResponse {
        let (status, body) = match self {
            Self::Forbidden(reason) => (403, *reason),
            Self::NotFound => (404, "Not found"),
            Self::Gone => (410, SPENT),
        };
        let mut response = ErrorResponse::new(Some(body.to_owned()));
        *response.status_mut() = tungstenite::http::StatusCode::from_u16(status)
            .expect("the refusal statuses are valid");
        response
    }
}

/// Checks a handshake's headers and path, answering the token it presents.
/// The caller redeems the token, so a refused handshake never spends one.
pub(in crate::host) fn admit(request: &Request, port: u16) -> Result<Token, Refusal> {
    let headers = request.headers();
    if headers.contains_key(tungstenite::http::header::ORIGIN) {
        return Err(Refusal::Forbidden(
            "Web pages may not connect to this endpoint",
        ));
    }
    let host = headers
        .get(tungstenite::http::header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or_default();
    let loopback = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if !loopback.iter().any(|name| host.eq_ignore_ascii_case(name)) {
        return Err(Refusal::Forbidden("Connect through 127.0.0.1"));
    }
    if request.uri().query().is_some() {
        return Err(Refusal::NotFound);
    }
    request
        .uri()
        .path()
        .strip_prefix(PATH)
        .ok_or(Refusal::NotFound)
        .and_then(|token| Token::parse(token).ok_or(Refusal::Gone))
}

/// Accepts the handshake for `port`, spending its token through `redeem`.
/// The grant it redeemed is written to `admitted`.
pub(in crate::host) fn callback<'a>(
    port: u16,
    redeem: impl FnOnce(Token) -> Option<Grant> + 'a,
    admitted: &'a mut Option<Grant>,
) -> impl FnOnce(&Request, Response) -> Result<Response, ErrorResponse> + 'a {
    move |request, response| {
        let grant = admit(request, port)
            .and_then(|token| redeem(token).ok_or(Refusal::Gone))
            .map_err(|refusal| refusal.response())?;
        *admitted = Some(grant);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(path: &str, headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().uri(path);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(()).unwrap()
    }

    fn lineage() -> Lineage {
        thread_local!(static LINEAGE: Lineage = Lineage(crate::model::TerminalId::new()));
        LINEAGE.with(|lineage| *lineage)
    }

    #[test]
    fn a_token_admits_one_connection_within_its_lifetime() {
        let mut tokens = Tokens::default();
        let start = Instant::now();
        let grant = Grant::Lineage {
            lineage: lineage(),
            session: None,
            approval: None,
        };
        let token = tokens.mint(grant, start).unwrap();
        assert_eq!(
            tokens.redeem(token, start + Duration::from_secs(59)),
            Some(grant)
        );
        assert_eq!(tokens.redeem(token, start + Duration::from_secs(59)), None);

        let token = tokens.mint(grant, start).unwrap();
        assert_eq!(tokens.redeem(token, start + TOKEN_LIFETIME), None);
    }

    #[test]
    fn minting_past_the_bound_expires_the_oldest() {
        let mut tokens = Tokens::default();
        let start = Instant::now();
        let grant = Grant::Lineage {
            lineage: lineage(),
            session: None,
            approval: None,
        };
        let minted: Vec<_> = (0..=UNSPENT_PER_CALLER as u64)
            .map(|step| {
                tokens
                    .mint(grant, start + Duration::from_millis(step))
                    .unwrap()
            })
            .collect();
        let person = tokens.mint(Grant::Person, start).unwrap();
        let now = start + Duration::from_secs(1);
        assert_eq!(tokens.redeem(minted[0], now), None);
        assert!(
            minted[1..]
                .iter()
                .all(|token| tokens.redeem(*token, now) == Some(grant))
        );
        assert_eq!(tokens.redeem(person, now), Some(Grant::Person));
    }

    #[test]
    fn revoking_a_lineage_expires_only_its_tokens() {
        let mut tokens = Tokens::default();
        let now = Instant::now();
        let own = tokens
            .mint(
                Grant::Lineage {
                    lineage: lineage(),
                    session: None,
                    approval: None,
                },
                now,
            )
            .unwrap();
        let other = Lineage(crate::model::TerminalId::new());
        let theirs = tokens
            .mint(
                Grant::Lineage {
                    lineage: other,
                    session: None,
                    approval: None,
                },
                now,
            )
            .unwrap();
        tokens.revoke(lineage());
        assert_eq!(tokens.redeem(own, now), None);
        assert_eq!(
            tokens.redeem(theirs, now),
            Some(Grant::Lineage {
                lineage: other,
                session: None,
                approval: None,
            })
        );
    }

    #[test]
    fn the_url_round_trips_its_token() {
        let token = Token::random().unwrap();
        let url = url(4100, token);
        let path = url.strip_prefix("ws://127.0.0.1:4100").unwrap();
        let admitted = admit(&request(path, &[("host", "127.0.0.1:4100")]), 4100);
        assert_eq!(admitted, Ok(token));
        assert!(!format!("{token:?}").contains(&token.to_string()));
    }

    #[test]
    fn web_pages_and_other_hosts_are_refused() {
        let path = format!("{PATH}{}", "ab".repeat(32));
        let page = request(
            &path,
            &[("host", "127.0.0.1:9"), ("origin", "https://example.com")],
        );
        assert!(matches!(admit(&page, 9), Err(Refusal::Forbidden(_))));
        let rebound = request(&path, &[("host", "attacker.example:9")]);
        assert!(matches!(admit(&rebound, 9), Err(Refusal::Forbidden(_))));
        let other_port = request(&path, &[("host", "127.0.0.1:10")]);
        assert!(matches!(admit(&other_port, 9), Err(Refusal::Forbidden(_))));
        let missing = request(&path, &[]);
        assert!(matches!(admit(&missing, 9), Err(Refusal::Forbidden(_))));
        let named = request(&path, &[("host", "LOCALHOST:9")]);
        assert!(admit(&named, 9).is_ok());
    }

    #[test]
    fn only_the_endpoint_path_is_served() {
        let host = [("host", "127.0.0.1:9")];
        for path in ["/json/version", "/json", "/devtools/page/x", "/"] {
            assert_eq!(
                admit(&request(path, &host), 9),
                Err(Refusal::NotFound),
                "{path}"
            );
        }
        let short = format!("{PATH}abc");
        assert_eq!(admit(&request(&short, &host), 9), Err(Refusal::Gone));
        let query = format!("{PATH}{}?x=1", "ab".repeat(32));
        assert_eq!(admit(&request(&query, &host), 9), Err(Refusal::NotFound));
    }

    #[test]
    fn a_refused_handshake_spends_no_token() {
        let mut tokens = Tokens::default();
        let now = Instant::now();
        let token = tokens.mint(Grant::Person, now).unwrap();
        let path = format!("{PATH}{token}");
        let page = request(
            &path,
            &[("host", "127.0.0.1:9"), ("origin", "https://a.test")],
        );
        let mut admitted = None;
        let refused =
            callback(9, |token| tokens.redeem(token, now), &mut admitted)(&page, Response::new(()));
        assert_eq!(refused.unwrap_err().status(), 403);
        assert_eq!(admitted, None);
        assert_eq!(tokens.redeem(token, now), Some(Grant::Person));
    }
}
