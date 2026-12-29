//! The replaceable Claude reset transport. Claude Code 2.1.296 exposes no
//! reset control request or dynamic plan name, so this adapter uses its
//! private OAuth usage/reset and identity-verified profile endpoints.
//! Credentials are read only into this adapter and sent over curl's stdin,
//! never its arguments, logs, cache, or a response to the caller. We never
//! refresh or write credentials. The existing CLI probe owns token refresh.
use super::*;
use std::os::unix::fs::MetadataExt;

/// Where Claude's requests go unless told otherwise.
pub(in crate::account) use crate::account::claude_settings::CLAUDE_ADDRESS as BASE;
/// Bounds a runaway file only. Both files hold state that Claude Code grows
/// without limit, beside the one entry read here, and parsing keeps only that
/// entry in memory.
const FILE_LIMIT: u64 = 256 * 1024 * 1024;

/// The part of `.credentials.json` this adapter reads. The rest includes the
/// logins of every MCP server.
#[derive(serde::Deserialize)]
struct StoredLogin {
    #[serde(rename = "claudeAiOauth", default)]
    oauth: Value,
}

/// The part of `.claude.json` this adapter reads. The rest is mostly the
/// history of every project Claude Code has run in.
#[derive(serde::Deserialize)]
struct StoredAccount {
    #[serde(rename = "oauthAccount", default)]
    account: Value,
}

/// What a home's files say of its sign-in, without the sign-in itself. Not
/// `Debug`: the answers hold the ends of keys.
pub(super) struct SignIn {
    /// Whether a login is stored, expired or not: an expired plan is signed
    /// out, and never a reason to go on with a key. So is one that can't be
    /// read, as a key isn't known to be all there is.
    pub(super) stored: bool,
    /// What the reader answered when Claude asked whether to use a key, or
    /// `None` where that can't be read.
    pub(super) key_answers: Option<Value>,
}

/// Reads the sign-in stored in `home`, whose global configuration is at
/// `config`.
pub(super) fn sign_in(home: &Path, config: &Path) -> SignIn {
    #[derive(serde::Deserialize)]
    struct Config {
        #[serde(rename = "oauthAccount", default)]
        owner: Value,
        #[serde(rename = "customApiKeyResponses", default)]
        key_answers: Value,
    }

    let token = match read_json_within(&home.join(".credentials.json"), FILE_LIMIT) {
        Ok(StoredLogin { oauth }) => ["accessToken", "refreshToken"].iter().any(|token| {
            oauth[*token]
                .as_str()
                .is_some_and(|token| !token.trim().is_empty())
        }),
        Err(error) => error != FileError::Missing,
    };
    let (owner, key_answers) = match read_json_within::<Config>(config, FILE_LIMIT) {
        Ok(Config { owner, key_answers }) => (
            owner.as_object().is_some_and(|owner| !owner.is_empty()),
            Some(key_answers),
        ),
        Err(FileError::Missing) => (false, Some(Value::Null)),
        // macOS keeps the login in the keychain, so this was the only file
        // to tell of it.
        Err(_) => (cfg!(target_os = "macos"), None),
    };
    SignIn {
        stored: token || owner,
        key_answers,
    }
}

/// Leaves a made-up, expired login in `home`, for tests.
#[cfg(any(test, feature = "test-support"))]
pub fn store_fake_sign_in(home: &Path) {
    let login = json!({"claudeAiOauth": {"accessToken": "fake-token", "expiresAt": 1}});
    std::fs::write(home.join(".credentials.json"), login.to_string()).unwrap();
}

/// Why a request to Claude has no usable answer. It is shown and logged, so
/// it holds nothing of the request or the response but the status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestError {
    Status(u16),
    TimedOut,
    Unreachable,
    TooLarge,
    Unreadable,
    /// curl itself could not be run or spoken to.
    Transport,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(status @ (401 | 403)) => {
                write!(formatter, "Claude refused this login (HTTP {status})")
            }
            Self::Status(429) => formatter.write_str("Claude is limiting checks (HTTP 429)"),
            Self::Status(status) => write!(formatter, "Claude answered with HTTP {status}"),
            Self::TimedOut => formatter.write_str("Claude did not answer in time"),
            Self::Unreachable => formatter.write_str("Claude could not be reached"),
            Self::TooLarge => formatter.write_str("Claude's answer was too large"),
            Self::Unreadable => formatter.write_str("Claude's answer could not be read"),
            Self::Transport => formatter.write_str("The request could not be sent"),
        }
    }
}

impl From<RequestError> for String {
    fn from(error: RequestError) -> Self {
        error.to_string()
    }
}

/// The answer in curl's `output`: the body, then a line with the status and
/// curl's own exit code. A body cut short still carries a 200, so the exit
/// code decides first.
fn parse_response(output: &[u8]) -> Result<Value, RequestError> {
    let split = output
        .iter()
        .rposition(|b| *b == b'\n')
        .ok_or(RequestError::Transport)?;
    let (body, suffix) = output.split_at(split);
    let suffix = std::str::from_utf8(&suffix[1..]).map_err(|_| RequestError::Transport)?;
    let (status, exit) = suffix.split_once(' ').ok_or(RequestError::Transport)?;
    match exit {
        "0" => {}
        "28" => return Err(RequestError::TimedOut),
        "63" => return Err(RequestError::TooLarge),
        // Name resolution, connection, TLS, and connections dropped midway.
        "5" | "6" | "7" | "16" | "18" | "35" | "52" | "55" | "56" | "60" | "92" => {
            return Err(RequestError::Unreachable);
        }
        // An older curl prints the variable's name; its status still tells.
        _ if status == "000" || exit.bytes().all(|b| b.is_ascii_digit()) => {
            return Err(RequestError::Transport);
        }
        _ => {}
    }
    match status.parse::<u16>() {
        Ok(200..=299) => serde_json::from_slice(body).map_err(|_| RequestError::Unreadable),
        Ok(status) => Err(RequestError::Status(status)),
        Err(_) => Err(RequestError::Transport),
    }
}

/// What one check read of a login's resets.
#[derive(Debug)]
pub(super) struct Inventory {
    pub(super) resets: Vec<super::super::UsageReset>,
    pub(super) unread: Option<Unread>,
}

/// What a check could not read, and why.
#[derive(Debug)]
pub(super) struct Unread {
    pub(super) reason: String,
    pub(super) resets: UnreadResets,
}

/// The resets an earlier check is still the best evidence of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnreadResets {
    /// Whether any the answer leaves out may still exist, by kind.
    pub(super) granted: bool,
    pub(super) session: bool,
    /// Those the answer lists without deciding whether they can be used.
    pub(super) undecided: Vec<String>,
}

impl UnreadResets {
    pub(super) const ALL: Self = Self {
        granted: true,
        session: true,
        undecided: Vec::new(),
    };

    pub(super) fn contains(&self, kind: super::super::ResetKind) -> bool {
        match kind {
            super::super::ResetKind::Granted => self.granted,
            super::super::ResetKind::WeeklySession => self.session,
        }
    }

    /// Keeps in `snapshot` what `previous` read of these resets.
    ///
    /// A reset it could use stays usable, dated by that reading: a check that
    /// fails says nothing of the reset. Any other is unknown until a check
    /// reads it.
    pub(super) fn keep(
        &self,
        snapshot: &mut UsageSnapshot,
        previous: super::super::cache::Entry,
        now: u64,
    ) {
        let now_secs = (now / 1000) as i64;
        for mut reset in previous.snapshot.resets {
            // One used since that reading is dated by it, and one that this
            // check only half read may be counted from before that.
            let dated = reset.read_at.is_some();
            reset.read_at = reset.last_read(previous.inventory_observed_at);
            let stands = reset.read_at.is_some() && reset.is_available(now_secs);
            if !stands {
                reset.forget();
            }
            if let Some(listed) = snapshot.resets.iter_mut().find(|read| read.id == reset.id) {
                let used = dated && reset.available_count < listed.available_count;
                if self.undecided.contains(&reset.id)
                    && (used || stands && listed.same_grant(&reset))
                {
                    *listed = reset;
                }
            } else if self.contains(reset.kind) {
                snapshot.resets.push(reset);
            }
        }
        // This check did read the limits, which may have reset since.
        let windows = snapshot.windows.clone();
        let observed_at = snapshot.observed_at;
        super::super::claude::update_reset_holds(snapshot, &windows, observed_at, now);
    }
}

fn reports_resets(body: &Value) -> bool {
    body.get("cedar_ember").is_some() || body.get("juniper_tide").is_some()
}

/// The inventory in the answers to the two reads.
fn settle_inventory(
    grants: Result<Value, RequestError>,
    sessions: Result<Value, RequestError>,
    now: u64,
) -> Result<Inventory, String> {
    // Neither is a reset inventory unless it is an object.
    let object = |answer: Result<Value, RequestError>| {
        answer.and_then(|body| {
            body.is_object()
                .then_some(body)
                .ok_or(RequestError::Unreadable)
        })
    };
    const GRANTS: &str = "reading the reset list";
    const SESSIONS: &str = "reading the resets offered at a limit";
    match (object(grants), object(sessions)) {
        (Ok(grants), Ok(sessions)) => {
            if !reports_resets(&grants) && !reports_resets(&sessions) {
                return Err("Claude's answer did not mention resets".into());
            }
            Ok(Inventory {
                resets: complete_inventory(&grants, &sessions, now),
                unread: None,
            })
        }
        (Err(grants), Err(sessions)) if grants == sessions => Err(grants.into()),
        (Err(grants), Err(sessions)) => Err(format!(
            "{grants} when {GRANTS}, and {sessions} when {SESSIONS}"
        )),
        (Ok(body), Err(error)) => {
            partial_inventory(&body, false, format!("{error} when {SESSIONS}"), now)
        }
        (Err(error), Ok(body)) => {
            partial_inventory(&body, true, format!("{error} when {GRANTS}"), now)
        }
    }
}

/// What one of the two answers tells by itself. A grant's effect must be
/// understood in both before it can be spent, and the unread answer could
/// also offer a grant this one does not, so grants are counted but none is
/// usable. Only the read at a limit speaks for the session reset, so
/// `at_limit` keeps that one as reported.
fn partial_inventory(
    body: &Value,
    at_limit: bool,
    reason: String,
    now: u64,
) -> Result<Inventory, String> {
    use super::super::{ResetKind, claude::parse_resets, resets::ResetRestriction};

    if !reports_resets(body) {
        return Err(reason);
    }
    let mut resets = parse_resets(body, now);
    let mut undecided = Vec::new();
    for reset in &mut resets {
        if at_limit && reset.kind == ResetKind::WeeklySession {
            continue;
        }
        let program = match reset.kind {
            ResetKind::Granted => &body["cedar_ember"],
            ResetKind::WeeklySession => &body["juniper_tide"],
        };
        // The other answer could still offer one this program doesn't, or
        // offers only at a limit. An answer that offers the program and not
        // the reset, or says when or why it can't be used, speaks for itself.
        let open = match reset.restriction {
            None => reset.usable || program["eligible"].as_bool() != Some(true),
            Some(restriction) => restriction == ResetRestriction::RequiresLimit,
        };
        if open && !reset.scopes.is_empty() {
            undecided.push(reset.id.clone());
        }
        reset.usable = false;
        reset.unused_limit_hold = None;
        reset.claude_usage = None;
        // These hold wherever the grant is offered.
        reset.restriction = reset.restriction.filter(|restriction| {
            matches!(
                restriction,
                ResetRestriction::Paused | ResetRestriction::StartsAt(_)
            )
        });
    }
    Ok(Inventory {
        resets,
        unread: Some(Unread {
            reason,
            resets: UnreadResets {
                // A program that is not offered can leave its grants out.
                granted: body["cedar_ember"]["eligible"].as_bool() != Some(true),
                session: !at_limit,
                undecided,
            },
        }),
    })
}

fn complete_inventory(body: &Value, sessions: &Value, now: u64) -> Vec<super::super::UsageReset> {
    use super::super::claude::parse_resets;

    let mut anytime = parse_resets(&json!({"cedar_ember":body["cedar_ember"]}), now);
    let mut wall = parse_resets(&json!({"cedar_ember":sessions["cedar_ember"]}), now);
    // A grant's eligibility depends on the offer context. Its effect
    // must be understood in both responses before we can spend it.
    let incomplete: std::collections::BTreeSet<_> = anytime
        .iter()
        .chain(&wall)
        .filter(|reset| reset.scopes.is_empty())
        .map(|reset| reset.id.clone())
        .collect();
    for reset in anytime.iter_mut().chain(&mut wall) {
        if incomplete.contains(&reset.id) {
            reset.scopes.clear();
            reset.usable = false;
            reset.unused_limit_hold = None;
            reset.claude_usage = None;
        }
    }
    // Claude Code asks at_wall for rejected-limit offers and uses the
    // cedar_ember query for its anytime command. These are separate offer
    // contexts, so an ineligible anytime block cannot veto a usable wall
    // offer. Select the complete block, keeping its grant order/counts.
    let wall_offer = sessions["cedar_ember"]["eligible"].as_bool() == Some(true)
        && sessions["cedar_ember"]["at_limit"].as_bool() == Some(true)
        && wall.iter().any(|reset| reset.is_available(now as i64));
    let (mut selected, other) = if wall_offer || !body["cedar_ember"].is_object() {
        (wall, anytime)
    } else {
        (anytime, wall)
    };
    for reset in other {
        if reset.scopes.is_empty() && !selected.iter().any(|chosen| chosen.id == reset.id) {
            selected.push(reset);
        }
    }
    let session = sessions
        .get("juniper_tide")
        .unwrap_or(&body["juniper_tide"]);
    selected.extend(parse_resets(&json!({"juniper_tide":session}), now));
    selected
}

pub(super) struct Client {
    base: String,
    bearer: String,
    organization: String,
    version: String,
    subscription_type: Option<String>,
    rate_limit_tier: Option<String>,
    home_identity: Option<(u64, u64)>,
    fixture: bool,
}

impl Client {
    pub(super) async fn load(
        account: &Account,
        program: &Path,
        search_path: Option<&OsStr>,
    ) -> Result<Self, String> {
        let home = account
            .resolved_home()
            .ok_or("This account has no provider home")?;
        // A fixture marker always takes precedence over credential discovery,
        // including when malformed: real credentials can never reach a fake.
        let fixture_path = home.join("fixture-reset-api.json");
        if tokio::fs::symlink_metadata(&fixture_path).await.is_ok() {
            return fixture_client(&home, &fixture_path).await;
        }
        // A fixture missing its local service must not fall back to production.
        if fixture_root(&home).await {
            return Err("The reset fixture service is unavailable".into());
        }
        // API-key, cloud and externally injected logins have no subscription
        // grants belonging to this on-disk login. Never mix those identities.
        // One the account's commands go without leaves them this login.
        if prepared_command(account, program, search_path)
            .1
            .keeps_credential()
        {
            return Err("Reset credits require the account's stored subscription login".into());
        }
        let StoredLogin { oauth } = read_json(home.join(".credentials.json"))
            .await
            .map_err(|error| error.of("Claude's stored login"))?;
        if !oauth["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "user:profile"))
        {
            return Err("Claude's login does not allow reading reset credits".into());
        }
        let bearer = oauth["accessToken"]
            .as_str()
            .filter(|token| {
                !token.is_empty()
                    && token.len() <= 16 * 1024
                    && token.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
                    })
            })
            .ok_or("Claude's subscription login is unavailable")?
            .to_owned();
        if oauth["expiresAt"]
            .as_u64()
            .is_some_and(|expires| expires <= now_ms())
        {
            return Err("Claude's subscription login needs refreshing".into());
        }
        let config = match account.launch_home() {
            Some(home) => home.join(".claude.json"),
            None => PathBuf::from(std::env::var_os("HOME").ok_or("The user home is unavailable")?)
                .join(".claude.json"),
        };
        let StoredAccount { account: stored } = read_json(config)
            .await
            .map_err(|error| error.of("Claude's settings file"))?;
        let organization = stored["organizationUuid"]
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .ok_or("Claude's account organization is unavailable")?
            .to_string();
        let mut version = command_with_path(account, program, search_path);
        version.arg("--version");
        let output = tokio::time::timeout(Duration::from_secs(5), async {
            let mut group = Group::spawn(version).await?;
            let mut output = Vec::new();
            let read = group.stdout()?.take(4096).read_to_end(&mut output).await;
            group.finish().await;
            read.map_err(|_| "Claude's version could not be read".to_owned())?;
            Ok::<_, String>(output)
        })
        .await
        .map_err(|_| "Claude's version did not answer in time")??;
        let version = std::str::from_utf8(&output)
            .ok()
            .and_then(|s| s.split_whitespace().next())
            .filter(|s| {
                !s.is_empty()
                    && s.len() < 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-'))
            })
            .ok_or("Claude's version could not be read")?
            .to_owned();
        Ok(Self {
            base: BASE.into(),
            bearer,
            organization,
            version,
            subscription_type: oauth["subscriptionType"].as_str().map(str::to_owned),
            rate_limit_tier: oauth["rateLimitTier"].as_str().map(str::to_owned),
            home_identity: tokio::fs::metadata(&home)
                .await
                .ok()
                .map(|metadata| (metadata.dev(), metadata.ino())),
            fixture: false,
        })
    }

    /// Every reset the login holds. One failed read of the two still tells
    /// what the other one says; see [`settle_inventory`].
    pub(super) async fn inventory(&self) -> Result<Inventory, String> {
        let grants = self
            .request("GET", "/api/oauth/usage?cedar_ember=1&skip_spend=1", None)
            .await;
        let sessions = self
            .request("GET", "/api/oauth/usage?at_wall=1&skip_spend=1", None)
            .await;
        settle_inventory(grants, sessions, now_ms() / 1000)
    }

    /// Verify the frozen bearer rather than trusting separate CLI metadata.
    pub(super) async fn verify_identity(&self, expected: &Identity) -> Result<(), String> {
        self.verified_profile(expected).await.map(|_| ())
    }

    /// Whose the frozen bearer is, against `reported`: `Some(true)` where the
    /// service names that login, `Some(false)` where it names another
    /// address, and `None` where it said neither.
    pub(super) async fn belongs_to(&self, reported: &Identity) -> Option<bool> {
        let profile = self.request("GET", "/api/oauth/profile", None).await.ok()?;
        if self.verify_profile(&profile, reported).is_ok() {
            return Some(true);
        }
        let named = profile_email(&profile).map(str::trim)?;
        let expected = reported.email.as_deref()?.trim();
        // An organization that differs, renamed perhaps, isn't another login.
        (!named.is_empty() && !named.eq_ignore_ascii_case(expected)).then_some(false)
    }

    /// Optional display metadata is fetched once per login, separately from
    /// the usage cadence. Consume verification never uses this display cache.
    pub(super) async fn plan(
        &self,
        expected: &Identity,
        reported: &super::super::claude::PlanMetadata,
        cache: Option<&Cache>,
        account_key: Option<&str>,
    ) -> Result<super::super::claude::PlanMetadata, String> {
        let Some((cache, key)) = cache.zip(account_key) else {
            return self
                .read_plan_profile(expected)
                .await
                .map(|profile| profile.or(self.plan_fallback(expected, reported)));
        };
        let binding = self.plan_binding(key, expected);
        let cache = cache.clone();
        let key = key.to_owned();
        // This per-account flight lock spans HTTP; the shared document lock
        // is held only during small reads/writes, never across provider I/O.
        let lock_cache = cache.clone();
        let lock_key = key.clone();
        let _flight = tokio::task::spawn_blocking(move || lock_cache.lock_plan(&lock_key))
            .await
            .map_err(|_| "The profile cache could not be opened")?
            .map_err(|_| "The profile cache could not be opened")?;
        let read_cache = cache.clone();
        let read_key = key.clone();
        let read_binding = binding.clone();
        let (epoch, profile) =
            tokio::task::spawn_blocking(move || read_cache.plan_profile(&read_key, &read_binding))
                .await
                .map_err(|_| "The profile cache could not be read")?;
        if let Some(profile) = profile {
            return self.cached_plan(profile, expected, reported);
        }
        // Persist the attempted lookup before sending. Crashes and failures
        // must not turn regular usage probes into repeated profile requests.
        let pending = super::super::cache::PlanProfile::new(binding.clone(), false, None, None);
        if !publish_plan(&cache, &key, epoch, pending).await? {
            return Err("This account's login changed; refresh and confirm again".into());
        }
        let result = self.read_plan_profile(expected).await;
        let profile = match &result {
            Ok(plan) => super::super::cache::PlanProfile::new(
                binding,
                true,
                plan.display_name.clone(),
                plan.rate_limit_tier.clone(),
            ),
            Err(_) => super::super::cache::PlanProfile::new(binding, false, None, None),
        };
        if !publish_plan(&cache, &key, epoch, profile).await? {
            return Err("This account's login changed; refresh and confirm again".into());
        }
        result.map(|profile| profile.or(self.plan_fallback(expected, reported)))
    }

    fn plan_binding(&self, key: &str, expected: &Identity) -> String {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for value in [
            key.to_owned(),
            expected
                .email
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
            self.organization.clone(),
            expected
                .organization
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
        ] {
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value.as_bytes());
        }
        if let Some((device, inode)) = self.home_identity {
            digest.update(device.to_be_bytes());
            digest.update(inode.to_be_bytes());
        }
        crate::digest::hex(&digest.finalize())
    }

    fn cached_plan(
        &self,
        profile: super::super::cache::PlanProfile,
        expected: &Identity,
        reported: &super::super::claude::PlanMetadata,
    ) -> Result<super::super::claude::PlanMetadata, String> {
        if !profile.verified {
            return Err("Claude profile metadata is unavailable for this login".into());
        }
        let mut plan = self.plan_fallback(expected, reported);
        plan.display_name = profile.display_name;
        // A missing profile tier may still be reported by the current CLI.
        plan.rate_limit_tier = profile.rate_limit_tier.or(plan.rate_limit_tier);
        Ok(plan)
    }

    fn plan_fallback(
        &self,
        expected: &Identity,
        reported: &super::super::claude::PlanMetadata,
    ) -> super::super::claude::PlanMetadata {
        super::super::claude::PlanMetadata {
            subscription_type: reported
                .subscription_type
                .clone()
                .or(self.subscription_type.clone())
                .or(expected.plan.clone()),
            display_name: None,
            rate_limit_tier: reported
                .rate_limit_tier
                .clone()
                .or(self.rate_limit_tier.clone()),
        }
    }

    async fn read_plan_profile(
        &self,
        expected: &Identity,
    ) -> Result<super::super::claude::PlanMetadata, String> {
        let profile = self.verified_profile(expected).await?;
        // No organization_type or cached oauthAccount display-name fallback:
        // a verified profile name is literal; its absence uses the CLI type.
        Ok(super::super::claude::plan_metadata(&json!({
            "plan_display_name": profile["organization"]["plan_display_name"],
            "rate_limit_tier": profile["organization"]["rate_limit_tier"],
        })))
    }

    async fn verified_profile(&self, expected: &Identity) -> Result<Value, String> {
        let profile = self.request("GET", "/api/oauth/profile", None).await?;
        self.verify_profile(&profile, expected)?;
        Ok(profile)
    }

    fn verify_profile(&self, profile: &Value, expected: &Identity) -> Result<(), String> {
        if profile_email(profile)
            .zip(expected.email.as_deref())
            .is_none_or(|(actual, expected)| {
                actual.trim().is_empty() || !actual.trim().eq_ignore_ascii_case(expected.trim())
            })
            || profile["organization"]["uuid"].as_str() != Some(self.organization.as_str())
            || expected
                .organization
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .is_some_and(|expected| {
                    profile["organization"]["name"]
                        .as_str()
                        .is_none_or(|actual| !actual.trim().eq_ignore_ascii_case(expected.trim()))
                })
        {
            return Err("This account's login changed; refresh and confirm again".into());
        }
        Ok(())
    }

    pub(super) async fn consume(&self, reset_id: &str, key: &str) -> Result<Value, String> {
        let body = if let Some(grant) = reset_id.strip_prefix("cedar_ember/") {
            if !super::super::claude::valid_grant_id(grant) {
                return Err("Invalid reset selection".into());
            }
            json!({"program":"cedar_ember", "grant_id":grant, "request_id":key})
        } else if reset_id == "juniper_tide" {
            // This API has no server idempotency contract and cannot be made
            // idempotent by cagents. The local journal only prevents sending
            // this operation twice; recovery rereads usage without another POST.
            json!({"program":"juniper_tide"})
        } else {
            return Err("This reset is no longer available".into());
        };
        self.request(
            "POST",
            &format!("/api/organizations/{}/reset_rate_limits", self.organization),
            Some(body),
        )
        .await
        .map_err(String::from)
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, RequestError> {
        let mut command = Command::new("/usr/bin/curl");
        command
            .args(["-q", "--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        // Config text and all secrets travel in a pipe, never /proc argv.
        let mut config = format!(
            r#"silent
connect-timeout = 5
max-time = 10
max-filesize = {}
retry = 0
max-redirs = 0
proto = "={}"
request = "{}"
url = "{}{}"
header = "Authorization: Bearer {}"
header = "Content-Type: application/json"
header = "anthropic-beta: oauth-2025-04-20"
header = "User-Agent: {}"
write-out = "\n%{{http_code}} %{{exitcode}}"
"#,
            OUTPUT_LIMIT,
            if self.fixture { "http" } else { "https" },
            method,
            self.base,
            path,
            self.bearer,
            user_agent(&self.version)
        );
        if self.fixture {
            config.push_str("noproxy = \"*\"\n");
        }
        if let Some(body) = body {
            let body = body.to_string().replace('\\', "\\\\").replace('"', "\\\"");
            config.push_str(&format!("data = \"{body}\"\n"));
        }
        let mut group = Group::spawn(command)
            .await
            .map_err(|_| RequestError::Transport)?;
        let stdin = group.child.stdin.take();
        let result = async {
            let mut stdin = stdin.ok_or(RequestError::Transport)?;
            stdin
                .write_all(config.as_bytes())
                .await
                .map_err(|_| RequestError::Transport)?;
            stdin
                .shutdown()
                .await
                .map_err(|_| RequestError::Transport)?;
            drop(stdin);
            let mut bytes = Vec::new();
            group
                .stdout()
                .map_err(|_| RequestError::Transport)?
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| RequestError::Transport)?;
            parse_response(&bytes)
        }
        .await;
        group.finish().await;
        result
    }
}

fn profile_email(profile: &Value) -> Option<&str> {
    let account = &profile["account"];
    account["email"]
        .as_str()
        .or_else(|| account["email_address"].as_str())
}

/// Claude Code's own agent. The server offers reset grants only to the
/// surfaces it recognizes; any other agent reads `ineligible_reason:
/// "surface"` with no grants.
fn user_agent(version: &str) -> String {
    format!("claude-cli/{version} (external, cli)")
}

/// A missing or unreadable-format file-store login is an observed login
/// transition. Expiry and unrelated transport/version failures are not.
/// Called only after Client::load failed; no provider request is performed.
pub(super) async fn login_was_removed(account: &Account) -> bool {
    if account.provider != Provider::Claude {
        return false;
    }
    let Some(home) = account.resolved_home() else {
        return false;
    };
    // A malformed marker or stopped fixture must never inspect credentials.
    // The ancestor check also protects a fixture whose provider home vanished.
    if tokio::fs::symlink_metadata(home.join("fixture-reset-api.json"))
        .await
        .is_ok()
        || fixture_root(&home).await
        || home
            .ancestors()
            .any(|path| path.join(".cagents-reset-fixture").is_file())
    {
        return false;
    }
    match read_json::<StoredLogin>(home.join(".credentials.json")).await {
        Ok(StoredLogin { oauth }) => oauth["accessToken"]
            .as_str()
            .is_none_or(|token| token.trim().is_empty()),
        Err(error) => matches!(error, FileError::Missing | FileError::Malformed),
    }
}

async fn publish_plan(
    cache: &Cache,
    key: &str,
    epoch: u64,
    profile: super::super::cache::PlanProfile,
) -> Result<bool, String> {
    let cache = cache.clone();
    let key = key.to_owned();
    tokio::task::spawn_blocking(move || cache.store_plan_profile(&key, epoch, profile))
        .await
        .map_err(|_| "The profile cache could not be written".to_owned())?
        .map_err(|_| "The profile cache could not be written".into())
}

/// Why one of Claude's files could not be read. No variant carries the
/// parser's error, which can quote what it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileError {
    Missing,
    Unreadable,
    TooLarge,
    Malformed,
}

impl FileError {
    fn of(self, file: &str) -> String {
        let problem = match self {
            Self::Missing => "is missing",
            Self::Unreadable => "could not be read",
            Self::TooLarge => "is too large",
            Self::Malformed => "is not valid JSON",
        };
        format!("{file} {problem}")
    }
}

async fn read_json<T: serde::de::DeserializeOwned + Send + 'static>(
    path: PathBuf,
) -> Result<T, FileError> {
    tokio::task::spawn_blocking(move || read_json_within(&path, FILE_LIMIT))
        .await
        .map_err(|_| FileError::Unreadable)?
}

/// Parses the file at `path` as it is read, so what `T` leaves out costs no
/// memory however much there is of it.
fn read_json_within<T: serde::de::DeserializeOwned>(
    path: &Path,
    limit: u64,
) -> Result<T, FileError> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};

    // Not blocking keeps a pipe left at the path from holding the probe.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => FileError::Missing,
            _ => FileError::Unreadable,
        })?;
    let metadata = file.metadata().map_err(|_| FileError::Unreadable)?;
    if !metadata.is_file() {
        return Err(FileError::Unreadable);
    }
    if metadata.len() > limit {
        return Err(FileError::TooLarge);
    }
    serde_json::from_reader(io::BufReader::new(file.take(limit))).map_err(|error| {
        if error.is_io() {
            FileError::Unreadable
        } else {
            FileError::Malformed
        }
    })
}

async fn fixture_root(home: &Path) -> bool {
    let Ok(home) = tokio::fs::canonicalize(home).await else {
        return false;
    };
    home.ancestors()
        .any(|path| path.join(".cagents-reset-fixture").is_file())
}

async fn fixture_client(home: &Path, marker: &Path) -> Result<Client, String> {
    if !cfg!(debug_assertions) || !fixture_root(home).await {
        return Err("Reset fixtures require an isolated development fixture".into());
    }
    let value: Value = read_json(marker.to_owned())
        .await
        .map_err(|error| error.of("The reset fixture marker"))?;
    let home = tokio::fs::canonicalize(home)
        .await
        .map_err(|_| "Fixture home is unavailable")?;
    // The account's actual default store can never become a fixture target.
    let real_home = passwd_home();
    if real_home
        .as_ref()
        .is_none_or(|real| home == real.join(".claude"))
        || value["fixture"] != true
    {
        return Err("Reset fixtures cannot use the real provider home".into());
    }
    let base = value["base_url"]
        .as_str()
        .ok_or("Fixture URL is unavailable")?;
    let port = base
        .strip_prefix("http://127.0.0.1:")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|port| *port > 0)
        .ok_or("Reset fixtures require an IPv4 loopback URL")?;
    Ok(Client {
        base: format!("http://127.0.0.1:{port}"),
        bearer: "cagents-fixture-only".into(),
        organization: "00000000-0000-4000-8000-000000000001".into(),
        version: "0.0.0-fixture".into(),
        subscription_type: value["subscription_type"].as_str().map(str::to_owned),
        rate_limit_tier: value["rate_limit_tier"].as_str().map(str::to_owned),
        home_identity: tokio::fs::metadata(&home)
            .await
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino())),
        fixture: true,
    })
}

fn passwd_home() -> Option<PathBuf> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 16 * 1024];
    // SAFETY: the reentrant function initializes entry and points only into
    // this live buffer; copy the directory before either leaves scope.
    unsafe {
        if libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        ) != 0
            || result.is_null()
        {
            return None;
        }
        Some(PathBuf::from(OsString::from_vec(
            std::ffi::CStr::from_ptr((*result).pw_dir)
                .to_bytes()
                .to_vec(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixture clients exist only in builds with debug assertions.
    #[cfg_attr(not(debug_assertions), ignore = "reset fixtures need debug assertions")]
    #[tokio::test]
    async fn fixture_marker_never_loads_real_credentials_or_accepts_nonloopback_urls() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".cagents-reset-fixture"), "fixture").unwrap();
        let home = root.path().join("provider");
        std::fs::create_dir(&home).unwrap();
        let marker = home.join("fixture-reset-api.json");
        // A poisoned credential file must be irrelevant on every marker path.
        std::fs::write(home.join(".credentials.json"), "must never be parsed").unwrap();
        let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), home.clone());
        for base in [
            "https://api.anthropic.com",
            "http://localhost:1234",
            "http://127.0.0.1:1234/path",
            "http://127.0.0.1:1234@evil.test",
        ] {
            std::fs::write(&marker, json!({"base_url":base,"fixture":true}).to_string()).unwrap();
            assert!(
                Client::load(&account, Path::new("/missing/claude"), None)
                    .await
                    .is_err()
            );
        }
        std::fs::write(
            &marker,
            json!({"base_url":"http://127.0.0.1:1234","fixture":true}).to_string(),
        )
        .unwrap();
        let client = Client::load(&account, Path::new("/missing/claude"), None)
            .await
            .unwrap();
        assert_eq!(client.bearer, "cagents-fixture-only");
        assert_eq!(client.subscription_type, None);
        assert_eq!(client.rate_limit_tier, None);
        std::fs::write(
            &marker,
            json!({"base_url":"http://127.0.0.1:1234","fixture":true,
            "subscription_type":"max","rate_limit_tier":"default_claude_max_5x",
            "plan_display_name":"Ultra","plan_email":"fixture@example.test"})
            .to_string(),
        )
        .unwrap();
        let client = Client::load(&account, Path::new("/missing/claude"), None)
            .await
            .unwrap();
        assert_eq!(client.subscription_type.as_deref(), Some("max"));
        assert_eq!(
            client.rate_limit_tier.as_deref(),
            Some("default_claude_max_5x")
        );
        std::fs::remove_file(&marker).unwrap();
        assert!(
            Client::load(&account, Path::new("/missing/claude"), None)
                .await
                .is_err(),
            "a stopped fixture cannot fall back to production"
        );
    }
    #[tokio::test]
    async fn removed_login_detection_distinguishes_absent_auth_from_expiry() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("provider");
        std::fs::create_dir(&home).unwrap();
        let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), home.clone());
        assert!(login_was_removed(&account).await);
        let credentials = home.join(".credentials.json");
        for body in [
            "not-json",
            "{}",
            r#"{"claudeAiOauth":{}}"#,
            r#"{"claudeAiOauth":{"accessToken":null}}"#,
            r#"{"claudeAiOauth":{"accessToken":""}}"#,
        ] {
            std::fs::write(&credentials, body).unwrap();
            assert!(login_was_removed(&account).await);
        }
        // A fake stored token exists even when expired or profile scope is
        // absent. Neither state proves a sign-out, and no command is run.
        std::fs::write(
            &credentials,
            json!({"claudeAiOauth":{"accessToken":"fake-stored-token","expiresAt":0,"scopes":[]}})
                .to_string(),
        )
        .unwrap();
        std::fs::write(home.join(".claude.json"), "unreadable config").unwrap();
        assert!(!login_was_removed(&account).await);
    }

    #[tokio::test]
    async fn removed_login_detection_never_reads_fixture_credentials() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("provider");
        std::fs::create_dir(&home).unwrap();
        let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), home.clone());
        std::fs::write(
            home.join(".credentials.json"),
            "malformed credentials must stay irrelevant",
        )
        .unwrap();
        let marker = home.join("fixture-reset-api.json");
        std::fs::write(&marker, "malformed fixture marker").unwrap();
        assert!(!login_was_removed(&account).await);
        std::fs::remove_file(marker).unwrap();
        std::fs::write(
            root.path().join(".cagents-reset-fixture"),
            "isolated fixture",
        )
        .unwrap();
        assert!(!login_was_removed(&account).await);
        std::fs::remove_file(home.join(".credentials.json")).unwrap();
        std::fs::remove_dir(home).unwrap();
        assert!(
            !login_was_removed(&account).await,
            "removed fixture home cannot fall through to real credential discovery"
        );
    }
}

#[cfg(test)]
mod offer_context_tests {
    use super::*;
    use std::io::{Read, Write};

    fn server(responses: Vec<Value>) -> (Client, std::thread::JoinHandle<()>) {
        let requests = responses
            .into_iter()
            .enumerate()
            .map(|(index, body)| {
                let path = if index == 0 {
                    "/api/oauth/usage?cedar_ember=1&skip_spend=1"
                } else {
                    "/api/oauth/usage?at_wall=1&skip_spend=1"
                };
                (path, body)
            })
            .collect();
        read_server(requests)
    }

    fn read_server(responses: Vec<(&'static str, Value)>) -> (Client, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            for (path, response) in responses {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        // A BSD stream inherits the listener's O_NONBLOCK.
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            break stream;
                        }
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(10))
                        }
                        Err(error) => panic!("fake offer request did not arrive: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 1024];
                    let count = match stream.read(&mut chunk) {
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        read => read.unwrap(),
                    };
                    assert!(count > 0 && request.len() < 16 * 1024);
                    request.extend_from_slice(&chunk[..count]);
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with(&format!("GET {path} ")));
                assert!(request.contains("Authorization: Bearer cagents-fixture-only\r\n"));
                assert!(
                    request
                        .contains("\r\nUser-Agent: claude-cli/0.0.0-fixture (external, cli)\r\n"),
                    "reset reads must identify as Claude Code's CLI surface"
                );
                let body = response.to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        (
            Client {
                base: format!("http://127.0.0.1:{port}"),
                bearer: "cagents-fixture-only".into(),
                organization: "00000000-0000-4000-8000-000000000001".into(),
                version: "0.0.0-fixture".into(),
                subscription_type: None,
                rate_limit_tier: None,
                home_identity: Some((1, 1)),
                fixture: true,
            },
            worker,
        )
    }

    fn offer(id: &str, eligible: bool, at_limit: bool, window: &str) -> Value {
        json!({"cedar_ember":{"eligible":eligible,"at_limit":at_limit,"next_grant_id":id,
            "grants":[{"id":id,"resets_left":2,"clears":[window],"usable_now":true,"use_requires_limit":false}]}})
    }

    #[tokio::test]
    async fn different_reads_select_one_coherent_usable_offer_context() {
        let (client, server) = server(vec![
            offer("anytime", false, false, "seven_day"),
            offer("wall", true, true, "seven_day_overage_included"),
        ]);
        let resets = client.inventory().await.unwrap().resets;
        server.join().unwrap();
        assert_eq!(resets.len(), 1);
        assert_eq!(resets[0].id, "cedar_ember/wall");
        assert_eq!(resets[0].available_count, 2);
        assert_eq!(
            resets[0].scopes,
            [super::super::super::ResetScope::Model("Fable".into())]
        );
        assert!(resets[0].is_available((now_ms() / 1000) as i64));
        let (client, server) = self::server(vec![
            offer("anytime", true, false, "seven_day"),
            offer("wall", false, true, "seven_day_overage_included"),
        ]);
        let resets = client.inventory().await.unwrap().resets;
        server.join().unwrap();
        assert_eq!(resets.len(), 1);
        assert_eq!(resets[0].id, "cedar_ember/anytime");
        assert_eq!(
            resets[0].scopes,
            [super::super::super::ResetScope::AccountWeekly]
        );
        assert!(resets[0].is_available((now_ms() / 1000) as i64));
    }

    #[tokio::test]
    async fn either_offer_can_show_that_a_grants_scope_is_incomplete() {
        let mut wall = offer("shared", true, true, "seven_day");
        wall["cedar_ember"]["grants"][0]["clears"] = json!(["seven_day", "new_allowance"]);
        let mut anytime = offer("shared", true, false, "seven_day");
        let unrelated = offer("other", true, false, "five_hour");
        anytime["cedar_ember"]["grants"]
            .as_array_mut()
            .unwrap()
            .push(unrelated["cedar_ember"]["grants"][0].clone());

        for (anytime, expected_usable) in [
            (json!({"cedar_ember": {"grants": []}}), &[][..]),
            (anytime, &["cedar_ember/other"][..]),
        ] {
            let (client, worker) = server(vec![anytime, wall.clone()]);
            let resets = client.inventory().await.unwrap().resets;
            worker.join().unwrap();
            let grant = resets
                .iter()
                .find(|reset| reset.id == "cedar_ember/shared")
                .unwrap();
            assert_eq!(grant.available_count, 2);
            assert!(grant.scopes.is_empty());
            assert!(!grant.usable);
            let now = (now_ms() / 1000) as i64;
            let usable: Vec<_> = resets
                .iter()
                .filter(|reset| reset.is_available(now))
                .map(|reset| reset.id.as_str())
                .collect();
            assert_eq!(usable, expected_usable);
        }
    }
    fn profile() -> Value {
        json!({"account":{"email":"fixture@example.test"},
            "organization":{"uuid":"00000000-0000-4000-8000-000000000001","name":"Fixture workspace"}})
    }

    fn identity() -> Identity {
        Identity {
            email: Some("fixture@example.test".into()),
            organization: Some("Fixture workspace".into()),
            plan: Some("legacy-subscription".into()),
            disputed_by: None,
        }
    }

    fn reported() -> super::super::super::claude::PlanMetadata {
        super::super::super::claude::plan_metadata(&json!({"subscription_type":"max"}))
    }

    fn named_profile(name: &str) -> Value {
        let mut value = profile();
        value["organization"]["plan_display_name"] = json!(name);
        value["organization"]["organization_type"] = json!("claude_max");
        value["organization"]["rate_limit_tier"] = json!("default_claude_max_20x");
        value
    }

    #[tokio::test]
    async fn profile_plan_is_shared_once_across_windows_and_access_token_refreshes() {
        for (profile_name, expected_label) in [
            ("Future: Ultra / 20x", "Future: Ultra / 20x"),
            ("Max", "Max 20x"),
            ("Ultra", "Ultra"),
        ] {
            let (mut client, server) =
                read_server(vec![("/api/oauth/profile", named_profile(profile_name))]);
            let directory = tempfile::tempdir().unwrap();
            let first_window = Cache::at(directory.path());
            let second_window = Cache::at(directory.path());
            let expected = identity();
            let report = reported();
            let (first, second) = tokio::join!(
                client.plan(
                    &expected,
                    &report,
                    Some(&first_window),
                    Some("claude:/home")
                ),
                client.plan(
                    &expected,
                    &report,
                    Some(&second_window),
                    Some("claude:/home")
                ),
            );
            assert_eq!(first.unwrap().name().as_deref(), Some(expected_label));
            assert_eq!(second.unwrap().name().as_deref(), Some(expected_label));
            server.join().unwrap();
            // The server is now closed. A force usage refresh or a changed access
            // token must still use this login's stored result without another GET.
            client.bearer = "cagents-fixture-refreshed-token".into();
            let result = client
                .plan(
                    &expected,
                    &report,
                    Some(&second_window),
                    Some("claude:/home"),
                )
                .await
                .unwrap();
            assert_eq!(result.name().as_deref(), Some(expected_label));
            assert_eq!(
                result.rate_limit_tier.as_deref(),
                Some("default_claude_max_20x")
            );
        }
    }

    #[tokio::test]
    async fn missing_profile_name_is_cached_and_falls_back_to_current_cli_type() {
        let mut legacy = profile();
        legacy["organization"]["organization_type"] = json!("claude_unrelated-type");
        legacy["organization"]["rate_limit_tier"] = json!("default_claude_max_20x");
        let (mut client, server) = read_server(vec![("/api/oauth/profile", legacy)]);
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        client.subscription_type = Some("stored-type".into());
        let first = client
            .plan(&identity(), &reported(), Some(&cache), Some("claude:/home"))
            .await
            .unwrap();
        assert_eq!(first.name().as_deref(), Some("max 20x"));
        assert_eq!(first.display_name, None);
        server.join().unwrap();
        client.bearer = "cagents-fixture-refreshed-token".into();
        assert_eq!(
            client
                .plan(&identity(), &reported(), Some(&cache), Some("claude:/home"))
                .await
                .unwrap()
                .name()
                .as_deref(),
            Some("max 20x"),
            "missing-name cache keeps the qualified CLI fallback without another profile read",
        );
        let next = super::super::super::claude::plan_metadata(
            &json!({"subscription_type":"future-subscription"}),
        );
        assert_eq!(
            client
                .plan(&identity(), &next, Some(&cache), Some("claude:/home"))
                .await
                .unwrap()
                .name()
                .as_deref(),
            Some("future-subscription")
        );
    }

    #[tokio::test]
    async fn identity_home_and_explicit_login_changes_refresh_profile() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "claude:/home";
        let expected = identity();
        let (client, server) = read_server(vec![("/api/oauth/profile", named_profile("Original"))]);
        client
            .plan(&expected, &reported(), Some(&cache), Some(key))
            .await
            .unwrap();
        server.join().unwrap();
        let mut changed = named_profile("Changed login");
        changed["account"]["email"] = json!("changed@example.test");
        let (client, server) = read_server(vec![("/api/oauth/profile", changed)]);
        let mut changed_identity = identity();
        changed_identity.email = Some("changed@example.test".into());
        assert_eq!(
            client
                .plan(&changed_identity, &reported(), Some(&cache), Some(key))
                .await
                .unwrap()
                .name()
                .as_deref(),
            Some("Changed login")
        );
        server.join().unwrap();
        let mut replacement = named_profile("Recreated home");
        replacement["account"]["email"] = json!("changed@example.test");
        let (mut client, server) = read_server(vec![("/api/oauth/profile", replacement)]);
        client.home_identity = Some((1, 2));
        assert_eq!(
            client
                .plan(&changed_identity, &reported(), Some(&cache), Some(key))
                .await
                .unwrap()
                .name()
                .as_deref(),
            Some("Recreated home")
        );
        server.join().unwrap();
        cache
            .settle(
                key,
                Some(super::super::super::cache::Settled::SignedIn { at: 1 }),
            )
            .unwrap();
        let mut relogin = named_profile("Same identity new sign-in");
        relogin["account"]["email"] = json!("changed@example.test");
        let (mut client, server) = read_server(vec![("/api/oauth/profile", relogin)]);
        client.home_identity = Some((1, 2));
        assert_eq!(
            client
                .plan(&changed_identity, &reported(), Some(&cache), Some(key))
                .await
                .unwrap()
                .name()
                .as_deref(),
            Some("Same identity new sign-in")
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn failed_or_mismatched_profile_is_not_polled_or_replaced_by_stale_name() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "claude:/home";
        let (client, server) = read_server(vec![("/api/oauth/profile", named_profile("Original"))]);
        client
            .plan(&identity(), &reported(), Some(&cache), Some(key))
            .await
            .unwrap();
        server.join().unwrap();
        let mut changed = identity();
        changed.email = Some("changed@example.test".into());
        let (client, server) =
            read_server(vec![("/api/oauth/profile", named_profile("Wrong login"))]);
        assert!(
            client
                .plan(&changed, &reported(), Some(&cache), Some(key))
                .await
                .is_err()
        );
        server.join().unwrap();
        assert!(
            client
                .plan(&changed, &reported(), Some(&cache), Some(key))
                .await
                .is_err(),
            "negative result prevents repeated profile requests"
        );
        let binding = client.plan_binding(key, &changed);
        let (_, profile) = cache.plan_profile(key, &binding);
        let profile = profile.unwrap();
        assert!(!profile.verified);
        assert_eq!(profile.display_name, None);
        assert_eq!(profile.rate_limit_tier, None);
        // Consumption still checks a fresh profile even when display metadata
        // is cached. It must never trust this negative or positive record.
        let (client, server) =
            read_server(vec![("/api/oauth/profile", named_profile("Wrong login"))]);
        assert!(client.verify_identity(&changed).await.is_err());
        server.join().unwrap();
    }
    #[tokio::test]
    async fn profile_metadata_and_consume_verification_require_all_identity_fields() {
        for field in ["email", "organization", "name"] {
            let mut body = named_profile("Unrelated profile");
            match field {
                "email" => body["account"]["email"] = json!("other@example.test"),
                "organization" => {
                    body["organization"]["uuid"] = json!("00000000-0000-4000-8000-000000000002")
                }
                _ => body["organization"]["name"] = json!("Other workspace"),
            }
            let (client, server) = read_server(vec![
                ("/api/oauth/profile", body.clone()),
                ("/api/oauth/profile", body),
            ]);
            assert!(
                client
                    .plan(&identity(), &reported(), None, None)
                    .await
                    .is_err(),
                "{field}"
            );
            assert!(
                client.verify_identity(&identity()).await.is_err(),
                "{field}"
            );
            server.join().unwrap();
        }
    }
}

#[cfg(test)]
mod unread_tests {
    use super::super::super::{
        ResetKind,
        resets::{ResetRestriction, inventory_lines},
    };
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn body(eligible: bool, session: bool) -> Value {
        json!({
            "cedar_ember": {"eligible": eligible, "at_limit": true, "grants": [
                {"id":"weekly","resets_left":1,"clears":["seven_day"],"usable_now":true,
                 "use_requires_limit":false},
                {"id":"paused","resets_left":1,"clears":["seven_day_opus"],"usable_now":false,
                 "paused":true,"use_requires_limit":false},
            ]},
            "juniper_tide": {"eligible": session, "arm": "reset", "available": true},
        })
    }

    #[test]
    fn curls_answer_says_which_way_a_request_failed() {
        for (output, expected) in [
            ("{\"a\":1}\n200 0", Ok(json!({"a": 1}))),
            ("{\"a\":1}\n200 %{exitcode}", Ok(json!({"a": 1}))),
            ("{}\n429 0", Err(RequestError::Status(429))),
            ("<html>\n</html>\n503 0", Err(RequestError::Status(503))),
            ("<html>\n200 0", Err(RequestError::Unreadable)),
            // The status arrived but the body never finished.
            ("{\"a\":\n200 28", Err(RequestError::TimedOut)),
            ("\n000 28", Err(RequestError::TimedOut)),
            ("\n000 6", Err(RequestError::Unreachable)),
            ("\n200 63", Err(RequestError::TooLarge)),
            ("\n000 2", Err(RequestError::Transport)),
            ("", Err(RequestError::Transport)),
        ] {
            assert_eq!(parse_response(output.as_bytes()), expected, "{output:?}");
        }
    }

    /// What a failed or half-failed check leaves of an earlier reading.
    #[test]
    fn a_check_that_fails_keeps_a_usable_reset_with_the_age_of_its_reading() {
        use super::super::super::{UsageReset, UsageStatus, cache::Entry, claude::parse_resets};
        const READ: u64 = (NOW - 300) * 1000;
        const EARLIER: u64 = READ - 60_000;
        let previous = || {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", READ);
            snapshot.resets = parse_resets(&body(true, true), NOW);
            snapshot
        };
        let kept = |unread: &UnreadResets,
                    answered: Vec<UsageReset>,
                    change: &dyn Fn(&mut UsageSnapshot)| {
            let mut previous = previous();
            change(&mut previous);
            let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", NOW * 1000);
            snapshot.resets = answered;
            let entry = Entry {
                identity: None,
                snapshot: previous,
                inventory_observed_at: Some(READ),
            };
            unread.keep(&mut snapshot, entry, NOW * 1000);
            snapshot
                .resets
                .into_iter()
                .map(|reset| (reset.id, reset.available_count, reset.usable, reset.read_at))
                .collect::<Vec<_>>()
        };
        let row = |id: &str, count, usable, read_at| (id.to_owned(), count, usable, read_at);
        let (weekly, paused, session) =
            ("cedar_ember/weekly", "cedar_ember/paused", "juniper_tide");
        assert_eq!(
            kept(&UnreadResets::ALL, vec![], &|_| ()),
            [
                row(weekly, 1, true, Some(READ)),
                row(paused, 1, false, Some(READ)),
                row(session, 1, true, Some(READ)),
            ]
        );
        // An older reading keeps its own age, and one that has expired since
        // then is no longer usable.
        assert_eq!(
            kept(&UnreadResets::ALL, vec![], &|snapshot| {
                snapshot.resets[0].read_at = Some(EARLIER);
                snapshot.resets[2].expires_at = Some(NOW as i64);
            }),
            [
                row(weekly, 1, true, Some(EARLIER)),
                row(paused, 1, false, Some(READ)),
                row(session, 1, false, Some(READ)),
            ]
        );

        // The one answer that came lists the grants but can't say that they
        // are usable, and says itself that one is paused.
        let half = settle_inventory(Err(RequestError::TimedOut), Ok(body(true, true)), NOW);
        let half = half.unwrap();
        let unread = half.unread.unwrap().resets;
        let answered = kept(&unread, half.resets.clone(), &|_| ());
        assert!(answered.contains(&row(weekly, 1, true, Some(READ))));
        assert!(answered.contains(&row(paused, 1, false, None)));
        // One used since the reading isn't listed again by such an answer.
        let used = kept(&unread, half.resets, &|snapshot| {
            snapshot.resets[0].available_count = 0;
            snapshot.resets[0].read_at = Some(READ);
        });
        assert!(used.contains(&row(weekly, 0, false, Some(READ))));

        // An answer that leaves a grant out of an offered program settles it.
        let gone = UnreadResets {
            granted: false,
            ..UnreadResets::ALL
        };
        assert_eq!(
            kept(&gone, vec![], &|_| ()),
            [row(session, 1, true, Some(READ))]
        );
    }

    #[test]
    fn a_failed_check_names_its_step_and_cause() {
        let error =
            |grants, sessions| settle_inventory(Err(grants), Err(sessions), NOW).unwrap_err();
        assert_eq!(
            error(RequestError::Status(429), RequestError::Status(429)),
            "Claude is limiting checks (HTTP 429)"
        );
        assert_eq!(
            error(RequestError::Status(500), RequestError::TimedOut),
            "Claude answered with HTTP 500 when reading the reset list, and Claude did not \
             answer in time when reading the resets offered at a limit"
        );
        assert_eq!(
            settle_inventory(Ok(json!({})), Ok(json!({})), NOW).unwrap_err(),
            "Claude's answer did not mention resets"
        );
        // The answer that came says nothing of resets, so nothing is known.
        assert!(settle_inventory(Ok(json!({})), Err(RequestError::TimedOut), NOW).is_err());
        assert!(settle_inventory(Ok(json!([])), Ok(json!([])), NOW).is_err());
    }

    #[test]
    fn one_answer_counts_grants_without_making_any_usable() {
        for at_limit in [false, true] {
            let failed = Err(RequestError::Status(500));
            let answer = Ok(body(true, true));
            let inventory = if at_limit {
                settle_inventory(failed, answer, NOW)
            } else {
                settle_inventory(answer, failed, NOW)
            }
            .unwrap();
            let unread = inventory.unread.unwrap();
            assert_eq!(
                unread.resets,
                UnreadResets {
                    granted: false,
                    session: !at_limit,
                    undecided: if at_limit {
                        vec!["cedar_ember/weekly".into()]
                    } else {
                        vec!["cedar_ember/weekly".into(), "juniper_tide".into()]
                    },
                }
            );
            assert!(
                unread
                    .reason
                    .starts_with("Claude answered with HTTP 500 when reading")
            );
            let usable: Vec<_> = inventory
                .resets
                .iter()
                .filter(|reset| reset.is_available(NOW as i64))
                .map(|reset| reset.kind)
                .collect();
            // Only the read at a limit speaks for the session reset.
            assert_eq!(
                usable,
                if at_limit {
                    vec![ResetKind::WeeklySession]
                } else {
                    vec![]
                }
            );
            assert_eq!(
                inventory.resets[1].restriction,
                Some(ResetRestriction::Paused)
            );
            assert_eq!(
                inventory_lines(&inventory.resets, true, NOW as i64),
                [
                    "1 Opus reset · paused by Claude",
                    if at_limit {
                        "1 Session reset"
                    } else {
                        "1 Session reset · couldn't be checked"
                    },
                    "1 Weekly reset · couldn't be checked",
                ]
            );
        }
        // A program that is not offered can leave grants out of its answer.
        let inventory =
            settle_inventory(Ok(body(false, false)), Err(RequestError::TimedOut), NOW).unwrap();
        assert!(inventory.unread.unwrap().resets.granted);
    }

    /// The login's owner is on record where the login itself is in a
    /// keychain.
    #[test]
    fn a_stored_sign_in_is_known_without_its_values() {
        let read = |login: Option<&str>, config: Option<&str>| {
            let directory = tempfile::tempdir().unwrap();
            let [home, path] =
                [".credentials.json", ".claude.json"].map(|file| directory.path().join(file));
            if let Some(login) = login {
                std::fs::write(&home, login).unwrap();
            }
            if let Some(config) = config {
                std::fs::write(&path, config).unwrap();
            }
            sign_in(directory.path(), &path)
        };
        for (login, config) in [
            (None, None),
            (None, Some("{}")),
            (Some(r#"{"mcpOAuth":{}}"#), Some(r#"{"oauthAccount":null}"#)),
            (Some(r#"{"claudeAiOauth":{"accessToken":" "}}"#), None),
        ] {
            let sign_in = read(login, config);
            assert!(!sign_in.stored, "{login:?} {config:?}");
            assert_eq!(sign_in.key_answers, Some(Value::Null));
        }
        for (login, config) in [
            (
                Some(r#"{"claudeAiOauth":{"accessToken":"fake-token","expiresAt":1}}"#),
                None,
            ),
            (
                Some(r#"{"claudeAiOauth":{"refreshToken":"fake-token"}}"#),
                None,
            ),
            (Some("not json"), None),
            (None, Some(r#"{"oauthAccount":{"emailAddress":"fake"}}"#)),
        ] {
            let sign_in = read(login, config);
            assert!(sign_in.stored, "{login:?} {config:?}");
        }
        let answers = read(
            None,
            Some(r#"{"customApiKeyResponses":{"approved":["tail"]}}"#),
        );
        assert_eq!(answers.key_answers, Some(json!({"approved": ["tail"]})));
        assert_eq!(read(None, Some("not json")).key_answers, None);
    }

    #[test]
    fn account_files_are_read_whatever_else_they_hold() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".claude.json");
        assert_eq!(
            read_json_within::<StoredAccount>(&path, FILE_LIMIT).err(),
            Some(FileError::Missing)
        );
        // Larger than the 256 KiB that used to fail every account.
        let history = "x".repeat(1024 * 1024);
        let stored = json!({"history": history, "oauthAccount": {"organizationUuid": "org"},
            "projects": {"fixture": {"history": history}}})
        .to_string();
        std::fs::write(&path, &stored).unwrap();
        let read: StoredAccount = read_json_within(&path, FILE_LIMIT).unwrap();
        assert_eq!(read.account["organizationUuid"], "org");
        assert_eq!(
            read_json_within::<StoredAccount>(&path, 1024).err(),
            Some(FileError::TooLarge)
        );
        std::fs::write(&path, &stored[..stored.len() - 1]).unwrap();
        assert_eq!(
            read_json_within::<StoredAccount>(&path, FILE_LIMIT).err(),
            Some(FileError::Malformed)
        );
        assert_eq!(
            read_json_within::<StoredAccount>(directory.path(), FILE_LIMIT).err(),
            Some(FileError::Unreadable)
        );
    }
}
