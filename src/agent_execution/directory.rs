//! A read-only directory of the provider conversations the daemon hosts.
//!
//! Every human chat, provider CLI in a terminal, delegated agent and
//! automation appears here, whoever started it, so that sessions working on
//! related things can find each other. Listing grants no control: closing,
//! interrupting and answering an agent are for its owner, the person and
//! agents with Full approvals.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::State;
use crate::{
    agent::{
        ActivityState, Provider,
        standing::{Failure, Standing},
    },
    model::{AgentId, RunId, TerminalId},
};

/// Which sessions a directory read returns. The caller itself is always
/// reported separately, whatever the scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    /// Sessions in the project that contains this directory. A directory
    /// outside every open project widens to `All`, and the reply says so.
    Containing(PathBuf),
    /// Sessions in this open project, identified by its repository key, by
    /// any directory inside it, or, as a relative path of one component, by
    /// its name.
    Project(PathBuf),
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Surface {
    Chat,
    Terminal,
}

/// How a listed session relates to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Relation {
    Myself,
    /// The session that owns the caller's agent.
    Parent,
    /// An agent the caller owns.
    Child,
    Peer,
}

/// Who a delegated agent works for, which may control it whatever its own
/// approvals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Owner {
    /// A CLI caller outside any cagents session.
    User,
    /// Every session of this lineage.
    Session(super::Lineage),
    Automation(uuid::Uuid),
}

impl From<&super::Origin> for Owner {
    fn from(origin: &super::Origin) -> Self {
        match origin {
            super::Origin::User | super::Origin::Browser => Self::User,
            super::Origin::Child { parent } => Self::Session(*parent),
            super::Origin::Automation { id } => Self::Automation(*id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegation {
    pub agent: AgentId,
    pub owner: Owner,
    pub run: Option<RunId>,
    pub run_state: Option<State>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The live session ID. It addresses this session until it exits; a
    /// relaunched or recovered session is listed under a new ID and the same
    /// lineage.
    pub id: TerminalId,
    pub surface: Surface,
    /// Absent only for the caller's own plain shell.
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
    pub provider: Option<Provider>,
    pub title: Option<String>,
    /// Daemon-owned channel membership, when this session belongs to one.
    #[serde(default)]
    pub channel: Option<crate::model::ChannelId>,
    /// Exact daemon-owned view, absent when membership is missing or ambiguous.
    #[serde(default)]
    pub view_scope: Option<super::Placement>,
    /// The channel's owning repository, independent of this session's cwd.
    #[serde(default)]
    pub channel_repository: Option<PathBuf>,
    /// Reported for the caller only: the channel its lineage last belonged
    /// to, which an agent it starts joins when its own view is missing or
    /// ambiguous.
    #[serde(skip)]
    pub lineage_channel: Option<ChannelHome>,
    pub state: ActivityState,
    pub directory: Option<PathBuf>,
    /// The checkout that contains `directory`: a repository or linked worktree.
    pub worktree: Option<PathBuf>,
    /// The open project's repository key and display name.
    pub project: Option<PathBuf>,
    pub project_name: Option<String>,
    pub delegation: Option<Delegation>,
    pub relation: Relation,
    /// Stable across this session's relaunches and recoveries.
    pub lineage: super::Lineage,
}

/// A channel and the project that owns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelHome {
    pub id: crate::model::ChannelId,
    pub repository: PathBuf,
}

/// Placement context uses a new reply so the directory entry remains readable
/// by CLIs retained across an update. Postcard cannot default an added field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Context {
    pub sessions: Sessions,
    pub lineage_channel: Option<ChannelHome>,
}

impl Context {
    pub fn into_sessions(mut self) -> Sessions {
        if let Some(caller) = &mut self.sessions.caller {
            caller.session.lineage_channel = self.lineage_channel;
        }
        self.sessions
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directory {
    /// The calling session; absent for a caller outside cagents.
    pub caller: Option<Entry>,
    /// The scope actually served, after a directory outside every open
    /// project widened to `All`.
    pub scope: Scope,
    /// Every other matching session, the caller's relatives first.
    pub sessions: Vec<Entry>,
}

/// A session as a listing, a channel or a transcript reports it: its
/// directory entry, and what someone picking up its work or messaging it
/// needs first.
///
/// Kept apart from [`Entry`], whose layout older `cagents` CLIs carried across
/// an update still decode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub session: Entry,
    /// The provider has exited. Its conversation stays readable with
    /// `cagents transcript` until the session is closed.
    pub exited: bool,
    /// The provider's last reported failure, such as a usage limit, in one line.
    pub failure: Option<String>,
    /// Unix milliseconds of the session's last observed activity, or of its
    /// last saved provider history.
    pub active_at: Option<u64>,
    /// The usage limit that stopped the conversation, until a later turn
    /// starts or the limit resets. Whatever its activity says, a limited
    /// session cannot act on a prompt or a message before then.
    pub limit: Option<UsageLimit>,
    /// The account the provider runs on, when the daemon can tell.
    pub account: Option<SessionAccount>,
    /// The daemon's estimate of the conversation's prompt cache, when it
    /// hosts the conversation and has seen it make a request.
    pub cache: Option<PromptCache>,
    /// Latest provider context reading, independent of prompt cache warmth.
    #[serde(default)]
    pub context: Option<ContextUsage>,
    /// What the conversation's first pending request asks, in a line. Absent
    /// unless a native chat waits on one: a terminal agent's requests are
    /// its own screen.
    #[serde(default)]
    pub request: Option<crate::chat::RequestSummary>,
    /// What goes on for an agent that does nothing itself: the commands it
    /// left running, or when its next turn is due. Absent in every other
    /// state.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_background_work",
        deserialize_with = "crate::agent::background::since_background_work"
    )]
    pub background: Option<crate::agent::background::Background>,
    /// What the daemon makes of everything it knows of the agent, where it
    /// was asked and could say; see [`crate::terminal_ipc::named::AgentStandings`].
    #[serde(skip)]
    pub standing: Option<Standing>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub tokens: u64,
    /// The auto-compaction budget, or the context window when no earlier
    /// compaction threshold is known.
    pub budget: Option<u64>,
}

impl ContextUsage {
    pub fn from_usage(usage: &crate::chat::Usage) -> Option<Self> {
        let budget = usage.context_budget();
        (usage.context_tokens > 0).then_some(Self {
            tokens: usage.context_tokens,
            budget: (budget > 0).then_some(budget),
        })
    }

    pub fn used_fraction(self) -> Option<f64> {
        self.budget.map(|budget| self.tokens as f64 / budget as f64)
    }
}

/// When a conversation's prompt cache likely expires. A provider keeps a
/// conversation's prompt cached for a while after each request; a message
/// that wakes the conversation after that reads its whole context again at
/// full price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCache {
    /// Unix milliseconds at which the latest model request started.
    pub requested_at: u64,
    /// How long the provider likely keeps the cache after a request.
    pub ttl_ms: u64,
    pub basis: TtlBasis,
    /// The conversation's context as of its latest request, in tokens: what
    /// waking it cold reads again.
    pub context_tokens: u64,
}

/// Where a cache lifetime estimate comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TtlBasis {
    /// The provider's documented lifetime, which observation hasn't
    /// contradicted.
    Assumed,
    /// What this account's conversations showed surviving.
    Observed,
    /// The lifetime the provider reported for the conversation's latest
    /// cache write.
    Reported,
    /// Nothing says how long the provider keeps it, so [`GUESSED_TTL_MS`]
    /// stands in. Only [`Member::prompt_cache`] makes one, for whoever reads
    /// the listing: no daemon sends it.
    #[serde(skip)]
    Guessed,
}

/// How long a cache is taken to last where nothing says: the longest any
/// provider keeps one by default, so that what is called cold mostly is.
pub const GUESSED_TTL_MS: u64 = 60 * 60 * 1000;

/// Context smaller than this costs little to read again, so nothing points
/// out that its cache went cold.
pub const COLD_CONTEXT_TOKENS: u64 = 10_000;

/// What waking a session whose cache went cold costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeCost {
    /// How long ago it was last active.
    pub inactive_ms: u64,
    /// The context its provider reads again.
    pub context_tokens: u64,
}

/// `cagents send` asks before it wakes a session at a cost above this.
pub const ASKED_ABOUT_TOKENS: u64 = 100_000;
/// How long a session is inactive before `cagents send` asks where neither
/// its provider nor its own requests said how long the cache lasts: no
/// provider documents keeping one longer, and a wrong guess here stops a
/// message, where in a listing it is only a word too many.
const ASKED_ABOUT_UNTOLD_MS: u64 = 24 * GUESSED_TTL_MS;

/// Whether a conversation's prompt cache likely still holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warmth {
    Warm,
    Cold,
    Unknown,
}

impl PromptCache {
    /// Unix milliseconds at which the cache likely expires.
    pub fn expires_at(&self) -> u64 {
        self.requested_at.saturating_add(self.ttl_ms)
    }
}

/// What a listing says a session is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Exited,
    Limited,
    Failed(Failure),
    Starting,
    Stopping,
    Reported(ActivityState),
}

impl Shown {
    pub const fn word(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::Limited => "limited",
            Self::Failed(failure) => failure.word(),
            Self::Starting => "starting",
            Self::Stopping => "stopping",
            Self::Reported(activity) => activity.label(),
        }
    }

    /// `known` where the reported activity says something false. The two are
    /// read a moment apart, so where they can't both hold the activity is left
    /// to speak for itself.
    pub fn correcting(reported: ActivityState, known: Standing) -> Option<Self> {
        let nothing_reported = matches!(reported, ActivityState::Idle | ActivityState::Unknown);
        // The turn is over: what it started, or planned, goes on without it.
        let turn_over = nothing_reported
            || matches!(
                reported,
                ActivityState::LeftRunning | ActivityState::Scheduled
            );
        match known {
            Standing::Limited => Some(Self::Limited),
            Standing::Failed(failure) if turn_over => Some(Self::Failed(failure)),
            Standing::Starting if nothing_reported => Some(Self::Starting),
            Standing::Stopping if reported == ActivityState::Working => Some(Self::Stopping),
            Standing::NotConnected if nothing_reported => {
                Some(Self::Reported(ActivityState::Unknown))
            }
            // It may ask for more than its provider knows of, such as to save
            // a command, and go on or finish while nobody has decided.
            Standing::Approval => Some(Self::Reported(ActivityState::Approval)),
            _ => None,
        }
    }
}

impl Member {
    /// What the session is doing, as a listing names it: a usage limit or an
    /// exit outranks the activity the provider last reported, and so does
    /// whatever else the daemon knows that makes that activity untrue. One
    /// that exited is named by what stopped it, where the daemon knows. A live
    /// terminal with no observed agent has none to name.
    pub fn shown(&self) -> Option<Shown> {
        if self.limit.is_some() {
            Some(Shown::Limited)
        } else if self.exited {
            Some(match self.standing {
                Some(Standing::Limited) => Shown::Limited,
                Some(Standing::Failed(failure)) => Shown::Failed(failure),
                _ => Shown::Exited,
            })
        } else if let Some(shown) = self
            .standing
            .and_then(|known| Shown::correcting(self.session.state, known))
        {
            Some(shown)
        } else {
            self.session
                .state
                .observed(self.session.provider)
                .map(Shown::Reported)
        }
    }

    /// Whether it waits for the person: its provider says so, or it asked for
    /// something its provider knows nothing of.
    pub fn waits_on_user(&self) -> bool {
        self.session.state.waits_on_user() || self.standing == Some(Standing::Approval)
    }

    /// The word for [`Self::shown`].
    pub fn state_label(&self) -> Option<&'static str> {
        self.shown().map(Shown::word)
    }

    /// The context, in tokens, that a message would make the provider read
    /// again at full price at `now`, in Unix milliseconds: the session is
    /// idle past its cache's likely expiry, with enough context for that to
    /// matter. A session never wakes itself, and an exited one can't be
    /// woken.
    pub fn cold_context(&self, now: u64) -> Option<u64> {
        let cache = self.prompt_cache()?;
        (!self.exited
            && self.session.relation != Relation::Myself
            && cache.context_tokens >= COLD_CONTEXT_TOKENS
            && self.warmth(now) == Warmth::Cold)
            .then_some(cache.context_tokens)
    }

    /// What a message would cost that wakes the session at `now`, in Unix
    /// milliseconds, where its cache went cold with enough context for that
    /// to matter. One a usage limit stops reads nothing until it lifts.
    pub fn wake_cost(&self, now: u64) -> Option<WakeCost> {
        let context_tokens = self.cold_context(now).filter(|_| self.limit.is_none())?;
        let active_at = self
            .seen_active_at()
            .or_else(|| Some(self.cache?.requested_at))?;
        Some(WakeCost {
            inactive_ms: now.saturating_sub(active_at),
            context_tokens,
        })
    }

    /// [`Self::wake_cost`] where it is worth asking the sender about first.
    pub fn asked_about(&self, now: u64) -> Option<WakeCost> {
        let told = self
            .cache
            .is_some_and(|cache| matches!(cache.basis, TtlBasis::Reported | TtlBasis::Observed));
        self.wake_cost(now).filter(|cost| {
            cost.context_tokens > ASKED_ABOUT_TOKENS
                && (told || cost.inactive_ms >= ASKED_ABOUT_UNTOLD_MS)
        })
    }

    /// Whether the conversation's prompt cache likely still holds at `now`,
    /// in Unix milliseconds. A working conversation keeps refreshing it, and
    /// an exited one is reopened with its system prompt rebuilt, so its cache
    /// no longer matches.
    pub fn warmth(&self, now: u64) -> Warmth {
        if self.exited {
            return Warmth::Cold;
        }
        if self.session.state == ActivityState::Working {
            return Warmth::Warm;
        }
        match self.prompt_cache().map(|cache| cache.expires_at()) {
            Some(expires_at) if now < expires_at => Warmth::Warm,
            Some(_) => Warmth::Cold,
            None => Warmth::Unknown,
        }
    }

    /// The daemon's estimate of the conversation's prompt cache, or a guess
    /// from when it was last active where the daemon has none: several
    /// providers say neither when they were asked nor how long they keep a
    /// cache. None where what it started, such as subagents, holds its turn
    /// open, as nothing tells when it handed over, and where its context is
    /// unknown, as in a terminal.
    pub fn prompt_cache(&self) -> Option<PromptCache> {
        self.cache.or_else(|| {
            if self.session.state == ActivityState::Background {
                return None;
            }
            Some(PromptCache {
                requested_at: self.seen_active_at()?,
                ttl_ms: GUESSED_TTL_MS,
                basis: TtlBasis::Guessed,
                context_tokens: self.context?.tokens,
            })
        })
    }

    /// When it was last active, in Unix milliseconds. A turn counts as
    /// activity only when it starts and ends, so one held up by a request was
    /// active when it asked.
    fn seen_active_at(&self) -> Option<u64> {
        let asked_at = self
            .request
            .as_ref()
            .and_then(|request| request.asked_at_ms);
        self.active_at.max(asked_at)
    }
}

/// A provider usage limit a session reached: its provider refused the latest
/// turn because the account it runs on is out of allowance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimit {
    /// The limit in a line, such as "Claude weekly limit reached".
    pub summary: String,
    /// When the provider said it resets, in its own words.
    pub reset: Option<String>,
    /// Unix seconds at which the account's exhausted usage window resets,
    /// when the daemon's latest usage reading for the account knows it.
    pub resets_at: Option<i64>,
}

impl UsageLimit {
    /// Whether a known reset has passed, so the limit no longer holds.
    pub fn has_reset(&self, now_ms: u64) -> bool {
        self.resets_at
            .is_some_and(|at| at >= 0 && (at as u64).saturating_mul(1000) <= now_ms)
    }
}

/// The account a session's provider runs on, and its allowance as the
/// daemon last observed it. It is the account summary `cagents account info`
/// reports, narrowed to what choosing a session to message needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionAccount {
    pub id: crate::account::AccountId,
    /// What the account is called: its label, or else its email. Absent
    /// when nothing names it; an older daemon gives only a label.
    pub label: Option<String>,
    /// How the account stands against its limits; absent when the daemon
    /// has no reading of it.
    pub status: Option<crate::account::UsageStatus>,
    pub remaining: Vec<crate::account::info::RemainingWindow>,
    /// The reading is too old, or one of its windows has reset since, so its
    /// figures are no basis for a plan.
    pub stale: bool,
    /// Unix milliseconds at which the reading was taken; absent with it.
    pub observed_at: Option<u64>,
    /// The provider's own word, in that reading, on whether the account may
    /// be used as usual, where it gives one (Codex does). It outranks the
    /// windows: Codex can permit usage with a window used up.
    pub ordinary_usage_allowed: Option<bool>,
}

impl SessionAccount {
    /// The window that limits the account most; see
    /// [`RemainingWindow::tightest`](crate::account::info::RemainingWindow::tightest).
    pub fn tightest(&self) -> Option<&crate::account::info::RemainingWindow> {
        crate::account::info::RemainingWindow::tightest(&self.remaining, self.verdict())
    }

    /// The summary of this account under `focus`; see
    /// [`RemainingWindow::summary`](crate::account::info::RemainingWindow::summary).
    pub fn summary(
        &self,
        focus: crate::account::AllowanceFocus,
    ) -> crate::account::UsageSummary<'_> {
        crate::account::info::RemainingWindow::summary(&self.remaining, self.verdict(), focus)
    }

    /// How the account stands now that some of its windows may have reset;
    /// see [`RemainingWindow::standing`](crate::account::info::RemainingWindow::standing).
    pub fn standing(&self) -> Option<crate::account::UsageStatus> {
        self.verdict().map(|verdict| {
            crate::account::info::RemainingWindow::standing(&self.remaining, verdict)
        })
    }

    fn verdict(&self) -> Option<crate::account::Verdict> {
        self.status.map(|status| crate::account::Verdict {
            status,
            ordinary_usage_allowed: self.ordinary_usage_allowed,
            observed_at: self.observed_at,
        })
    }
}

/// The caller and the sessions in a scope, as members: what a directory
/// read reports, with each session's usage limit and account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sessions {
    pub caller: Option<Member>,
    /// The scope actually served, after a directory outside every open
    /// project widened to `All`.
    pub scope: Scope,
    /// Every other matching session, the caller's relatives first.
    pub sessions: Vec<Member>,
}

/// What `channel move` needs to place a chat whose saved pane is unknown or
/// ambiguous from its directory entry alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PanePlacement {
    Unshown,
    Ambiguous,
}

/// A general session listing and its placement annotations from the same
/// registry read. Older CLIs continue to request `Context` or `Sessions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionsWithPlacement {
    pub context: Context,
    pub placement: std::collections::BTreeMap<TerminalId, PanePlacement>,
}

/// The sessions placed in one channel, including chats whose provider exited.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Members {
    pub channel: crate::model::ChannelId,
    /// The calling session, when it is in this channel.
    pub caller: Option<Member>,
    /// Every other member, most recently active first.
    pub sessions: Vec<Member>,
}

/// Which sessions a [`crate::terminal_ipc::named::SessionListing`] lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Listed {
    /// The sessions in a scope, as `SessionsWithPlacement` reads them.
    Scope(Scope),
    /// The members of this channel, or of the caller's own when absent, as
    /// `Members` reads them.
    Channel(Option<crate::model::ChannelId>),
}

/// The sessions a [`crate::terminal_ipc::named::SessionListing`] read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Listing {
    Sessions(SessionsWithPlacement),
    Members(Members),
}

/// A listing, and how many sessions of automations that answer permission
/// prompts it left out. Each such session quotes the requests of the
/// sessions it answers for, so a listing of the person's work shows them
/// only when asked to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListingWithAnswerers {
    pub listing: Listing,
    pub answerers_left_out: u32,
}
