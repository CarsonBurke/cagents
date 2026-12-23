//! What a Claude conversation's failure says about its login.
//!
//! Claude Code reports a rejected login as an assistant message marked with
//! an error code, whose text is written for a terminal: it names commands and
//! environment variables, and changes between releases. The code says that
//! Claude refused the credentials, never which credentials those were, so the
//! two are read together. Whether signing in again helps depends on the
//! latter: a key or token given to Claude through its environment outranks
//! the saved login, and no sign-in replaces it.

/// The code Claude gives an assistant message whose request was refused for
/// its credentials.
pub const REFUSED: &str = "authentication_failed";

/// The code the adapter gives such a report instead when it knows that Claude
/// was given a key or token of its own, which the words often don't say.
pub const EXTERNAL_REFUSED: &str = "external_authentication_failed";

/// Why Claude couldn't use the credentials it started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeLogin {
    /// The saved login ran out and could not be renewed.
    Expired,
    /// The account has no saved login.
    SignedOut,
    /// The saved login was revoked or refused.
    Refused,
    /// A key, token or gateway from Claude's environment was refused.
    External,
    /// Claude couldn't renew its saved login on this computer, as when the
    /// keychain is locked, the disk is full or another Claude is renewing it.
    Unrenewed,
}

impl ClaudeLogin {
    /// What `message` says, when it is Claude's own report of a rejected
    /// login. Only a report that opens with Claude's words, or that carries
    /// its code, is one: a tool or another agent can quote either.
    pub fn parse(message: &str) -> Option<Self> {
        let (code, text) = match super::failure::claude_error_parts(message) {
            Some((code, body)) => (Some(code), body),
            None => (None, message),
        };
        let said = opening(text);
        KNOWN
            .iter()
            .find(|(words, _)| said.starts_with(words))
            .map(|(_, login)| *login)
            .or_else(|| {
                let external = code == Some(EXTERNAL_REFUSED);
                (external || code == Some(REFUSED) || said.starts_with(UNATTRIBUTED)).then(|| {
                    if external || EXTERNAL.iter().any(|word| said.contains(word)) {
                        Self::External
                    } else {
                        Self::Refused
                    }
                })
            })
    }

    /// Whether signing in to the account again replaces what was refused.
    pub fn renewed_by_sign_in(self) -> bool {
        matches!(self, Self::Expired | Self::SignedOut | Self::Refused)
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::Expired => "Claude sign-in expired",
            Self::SignedOut => "Claude isn't signed in",
            Self::Refused => "Claude sign-in is no longer valid",
            Self::External => "Claude refused the key or token it was given",
            Self::Unrenewed => "Claude couldn't renew its sign-in",
        }
    }

    pub fn action(self) -> &'static str {
        match self {
            Self::Expired | Self::Refused => "Sign in again to continue.",
            Self::SignedOut => "Sign in to continue.",
            Self::External => {
                "It comes from the environment, so signing in won't replace it. Correct or remove it there, then start the chat again."
            }
            Self::Unrenewed => "Check the details, then try again.",
        }
    }
}

/// How Claude's reports open, as [`opening`] reads them. The most specific
/// comes first: some name a sign-in only as the alternative to a new token.
const KNOWN: &[(&str, ClaudeLogin)] = &[
    (
        "failed to authenticate: this login reached its time limit",
        ClaudeLogin::Expired,
    ),
    (
        "failed to authenticate: oauth session expired",
        ClaudeLogin::Expired,
    ),
    (
        "failed to authenticate: your claude.ai login expired",
        ClaudeLogin::Expired,
    ),
    (
        "failed to authenticate: oauth token revoked. set claude_code_oauth_token",
        ClaudeLogin::External,
    ),
    (
        "failed to authenticate: oauth token revoked",
        ClaudeLogin::Refused,
    ),
    ("login expired please run /login", ClaudeLogin::Expired),
    (
        "login reached its time limit please run /login",
        ClaudeLogin::Expired,
    ),
    (
        "session expired. please run /login to sign in again",
        ClaudeLogin::Expired,
    ),
    ("not logged in please run /login", ClaudeLogin::SignedOut),
    (
        "oauth token revoked please run /login",
        ClaudeLogin::Refused,
    ),
    ("invalid api key please run /login", ClaudeLogin::Refused),
    (
        "your sign-in was not accepted. run `claude auth login`",
        ClaudeLogin::Refused,
    ),
    (
        "invalid api key fix external api key",
        ClaudeLogin::External,
    ),
    (
        "oauth access token could not be refreshed:",
        ClaudeLogin::Unrenewed,
    ),
    ("failed to refresh oauth token:", ClaudeLogin::Unrenewed),
    ("could not refresh your login", ClaudeLogin::Unrenewed),
];

/// How a report opens that says only that the credentials were refused.
const UNATTRIBUTED: &str = "failed to authenticate. api error: 401";

/// What names a credential that isn't the saved login, in a report that
/// opens with none of the [`KNOWN`] words.
const EXTERNAL: &[&str] = &[
    "api key",
    "api_key",
    "apikey",
    "auth_token",
    "oauth_token",
    "aws",
    "bedrock",
    "google cloud",
    "gcloud",
    "vertex",
    "azure",
    "foundry",
    "gateway",
    "proxy",
    "broker",
];

/// The start of a report in lower case, with each run of space and of the dot
/// Claude separates its phrases with as one space. Bounded: a report can
/// quote a whole request.
fn opening(text: &str) -> String {
    const READ: usize = 512;
    let text = text.trim_start();
    let mut said = String::new();
    for word in text[..text.floor_char_boundary(READ)]
        .split(|c: char| c.is_whitespace() || c == '·')
        .filter(|word| !word.is_empty())
    {
        if !said.is_empty() {
            said.push(' ');
        }
        said.push_str(&word.to_ascii_lowercase());
    }
    said
}
