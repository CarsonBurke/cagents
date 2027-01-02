package dev.cagents.mobile.protocol

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.Transient

// The server-to-client messages of docs/mobile-api.md, API version 1. The
// definitions mirror crates/mobile-api/src/lib.rs. Every field the server may
// leave out has a default, and every enum decodes a value it doesn't know to
// its Unknown case.

const val API_VERSION = 1
const val MIN_API_VERSION = 1

@Serializable
data class Welcome(
    val api: Int,
    @SerialName("server_version") val serverVersion: String,
    val host: String? = null,
    @SerialName("conversation_details") val conversationDetails: Boolean = false,
    /** The optional capabilities the computer serves, including ones this app doesn't know. */
    val features: Set<String> = emptySet(),
    /** How the computer signs its push wakes, when it serves [Feature.PushWake]. */
    val push: PushOffer? = null,
    /**
     * The capabilities the computer serves but this phone's pairing doesn't
     * allow, such as [Feature.StartWork] for a phone paired before the person
     * was asked about it; pairing the phone again allows them.
     */
    val withheld: Set<String> = emptySet(),
    /** Names what this connection's messages go to, for [Call.MessageOutcome], under [Feature.MessageKeys]. */
    val service: String? = null,
    /** The computer's clock as it answered, which every moment it sends is on; null from one that doesn't say. */
    val now: Long? = null,
    /** The person's other computers that let this phone in as well. */
    @Serializable(with = IntroducedComputers::class)
    val computers: List<IntroducedComputer> = emptyList(),
) {
    /** Whether the computer serves [feature]; a computer from before `features` names none but details. */
    fun supports(feature: Feature): Boolean =
        feature.wire in features || (feature == Feature.ConversationDetails && conversationDetails)

    /** Whether the computer serves [feature] but not to this phone, until it is paired again. */
    fun withholds(feature: Feature): Boolean = feature.wire in withheld && !supports(feature)
}

/**
 * An optional capability a computer advertises in [Welcome.features]. A
 * control appears only when its feature is served; see docs/mobile-api.md.
 */
enum class Feature(override val wire: String) : WireEnum {
    /** Reading saved output, patches and images, and sending a photo. */
    ConversationDetails("conversation_details"),

    /** Sessions placed in the desktop sidebar's projects, channels and worktrees, and what a waiting one waits for. */
    Sidebar("sidebar"),

    /** [RequestField.choicesOnly]: which fields with choices also take a typed answer. */
    TypedAnswers("typed_answers"),

    /** [Choice.note]: denying an approval with a note to the agent. */
    ActionNotes("action_notes"),

    /** What each waiting session's request asks, in a line. */
    RequestSummaries("request_summaries"),

    /** [RequestSummary.token] and [RequestSummary.quick]: answering a request without watching its conversation. */
    AnswerUnwatched("answer_unwatched"),

    /** [ConversationState.controls]: taking back a queued message and sending the queue now. */
    QueueControl("queue_control"),

    /** Switching model, reasoning, permission mode and fast mode, and compacting. */
    ChatSettings("chat_settings"),

    /** Running the provider's slash commands and naming its skills. */
    SlashCommands("slash_commands"),

    /** Waking the phone through a push service when an agent needs the person; see [PushOffer]. */
    PushWake("push_wake"),

    /** Starting work: a new channel in an open project, and a new agent in a channel; see [WorkOptions]. */
    StartWork("start_work"),

    /** Sending up to [MAX_UPLOAD_IMAGES] photos with one message, where [ConversationDetails] sends one. */
    MultipleImages("multiple_images"),

    /** [Item.step], [FileChange.preview] and [ConversationState.finished]: steps named as the desktop names them. */
    StepTitles("step_titles"),

    /** Reading what a watched terminal agent printed above its screen, and [TerminalScreen.earlier]. */
    TerminalHistory("terminal_history"),

    /** Choosing a new agent's model, reasoning effort and account: [StartOffer.models] and [StartProvider.accounts]. */
    StartChoices("start_choices"),

    /** [Work]: the branches and pull requests in progress, and what each says and changes. */
    Work("work"),

    /** [WorkNext]: committing a branch's changes, pushing them and opening its pull request. */
    Publish("publish"),

    /** [MergeOffer]: merging a pull request, with all that stands against it shown first. */
    Merge("merge"),

    /** [Stewarding]: queueing work for an automation on the computer, and taking it off. */
    Steward("steward"),

    /** Finding a conversation the computer's providers keep, and going on with it; see [SavedConversation]. */
    History("history"),

    /** Sending files that aren't photos with a message, where the conversation takes attachments. */
    AttachFiles("attach_files"),

    /** Going on with a file whose connection dropped from what the computer has of it, with [Call.ResumeFile]. */
    ResumeUploads("resume_uploads"),

    /** Photos and files with a new chat's first message, with [Call.StartAttached]. */
    StartAttachments("start_attachments"),

    /** The slash commands and skills a new chat can begin with, with [Call.ReadWorkCommands]. */
    StartCommands("start_commands"),

    /** Finding out what became of a message whose answer was lost, by the key it went under; see [Call.MessageOutcome]. */
    MessageKeys("message_keys"),

    /** Reading the computer's accounts and what each has left, with [Call.ReadAccounts]. */
    Usage("usage"),

    /** Choosing the account a provider's new agents start on, with [Call.SetDefaultAccount]. */
    AccountDefault("account_default"),

    /** Reading how a conversation a usage limit stopped goes on, and changing it, with [Call.ReadLimitWait]. */
    LimitWaits("limit_waits"),

    /** [Item.pictures]: showing the pictures of an answer and of an agent's tools where they are. */
    Pictures("pictures"),
}

/**
 * What the phone registers with its push service: [vapid] is the computer's
 * P-256 public key, base64url, which signs every wake it sends.
 * [challenge], drawn for this connection, is what the phone signs to tell
 * the computer its endpoint; see [PushProof].
 */
@Serializable
data class PushOffer(val vapid: String, val challenge: String? = null)

@Serializable
data class RemoteError(
    val code: ErrorCode = ErrorCode.Unknown,
    val message: String = "",
)

@Serializable(with = ErrorCode.Serializer::class)
enum class ErrorCode(override val wire: String) : WireEnum {
    BadRequest("bad_request"),
    UnsupportedApi("unsupported_api"),
    UnknownOp("unknown_op"),
    NotFound("not_found"),
    NotWatching("not_watching"),
    NotWatchable("not_watchable"),
    NotAllowed("not_allowed"),
    Unavailable("unavailable"),
    Internal("internal"),

    /** The computer may or may not have done it; a change made with the same IDs can be asked for again. */
    OutcomeUnknown("outcome_unknown"),

    /** The agent was accepted but couldn't start, for the reason in the message; starting again takes a new key. */
    StartFailed("start_failed"),
    Unknown("");

    object Serializer : WireEnumSerializer<ErrorCode>("ErrorCode", entries, Unknown)
}

/** What became of a message, as [Call.MessageOutcome] finds. */
@Serializable(with = MessageOutcome.Serializer::class)
enum class MessageOutcome(override val wire: String) : WireEnum {
    Sent("sent"),

    /** It never arrived, and can't any more under its key: sending it again sends it once. */
    NotSent("not_sent"),

    /** The provider has yet to answer: ask again. */
    Pending("pending"),

    /** It may have been sent. */
    Unknown("unknown");

    object Serializer : WireEnumSerializer<MessageOutcome>("MessageOutcome", entries, Unknown)
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

@Serializable
data class SessionList(
    val sessions: List<Session> = emptyList(),
    /** In the desktop sidebar's order; null from a computer whose cagents predates it. */
    val projects: List<Project>? = null,
)

/** A project open on the computer, with its channels in the desktop sidebar's order. */
@Serializable
data class Project(
    val id: String,
    val name: String = "",
    val channels: List<ProjectChannel> = emptyList(),
)

/** A channel of a [Project]; the wire calls it `channel`. */
@Serializable
data class ProjectChannel(
    val id: String,
    /** Empty until the channel is named. */
    val title: String = "",
    /** The linked worktree it works in, by branch; null for the main checkout. */
    val worktree: String? = null,
)

@Serializable
data class Session(
    val id: String,
    val lineage: String = "",
    val surface: Surface = Surface.Unknown,
    val provider: String? = null,
    @SerialName("provider_label") val providerLabel: String? = null,
    val title: String? = null,
    val project: String? = null,
    @SerialName("project_id") val projectId: String? = null,
    val channel: String? = null,
    /** The linked worktree it works in, by branch; null in the main checkout. */
    val worktree: String? = null,
    val directory: String? = null,
    val activity: Activity = Activity.Unknown,
    @SerialName("waiting_for") val waitingFor: WaitingFor? = null,
    /** What goes on while it does nothing itself, for the person: a command it left running, or that it runs again. */
    val background: String? = null,
    /** What it is doing where [activity] alone would mislead; absent from an older computer. */
    val standing: AgentStanding? = null,
    /** What its pending request asks, in a line, while it waits on one. */
    val request: RequestSummary? = null,
    /** What it asked to save or schedule, and that the computer is where to decide it, to show as it is. */
    @SerialName("saved_request") val savedRequest: String? = null,
    val exited: Boolean = false,
    val failure: String? = null,
    /** The usage limit its [failure] is, when it is one. */
    val limit: SessionLimit? = null,
    @SerialName("active_at") val activeAt: Long? = null,
    val agent: Agent? = null,
    val watchable: Boolean = false,
    @SerialName("terminal_watchable") val terminalWatchable: Boolean = false,
)

@Serializable
data class TerminalScreen(
    val session: String,
    val activity: Activity = Activity.Unknown,
    @SerialName("last_output_at") val lastOutputAt: Long? = null,
    val columns: Int,
    val rows: Int,
    val lines: List<String> = emptyList(),
    val clipped: Boolean = false,
    /** Whether [Call.ReadTerminalHistory] has rows above these. */
    val earlier: Boolean = false,
)

/**
 * Rows a terminal printed, from top to bottom, as they stood when read. While
 * there are more, [above] is where these start: what [Call.ReadTerminalHistory]
 * takes to read the rows that end there.
 */
@Serializable
data class TerminalHistory(val columns: Int, val lines: List<String> = emptyList(), val above: String? = null)

@Serializable
data class TerminalEnded(
    val session: String,
    val message: String,
)

@Serializable(with = Surface.Serializer::class)
enum class Surface(override val wire: String) : WireEnum {
    Chat("chat"),
    Terminal("terminal"),
    Unknown("");

    object Serializer : WireEnumSerializer<Surface>("Surface", entries, Unknown)
}

@Serializable(with = Activity.Serializer::class)
enum class Activity(override val wire: String) : WireEnum {
    Idle("idle"),
    Working("working"),
    /** It needs the person: an approval, a question, or a finished turn awaiting an answer. */
    Waiting("waiting"),
    Unknown("unknown");

    object Serializer : WireEnumSerializer<Activity>("Activity", entries, Unknown)
}

/** What an agent is doing that [Activity] has no word for. */
@Serializable(with = AgentStanding.Serializer::class)
enum class AgentStanding(override val wire: String) : WireEnum {
    Starting("starting"),

    /** At work still, on a turn it was asked to stop. */
    Stopping("stopping"),

    /** Its work waits for something it runs in the background. */
    Background("background"),

    /** It finished and left something running. */
    LeftRunning("left_running"),

    /** It finished and runs again by itself. */
    Scheduled("scheduled"),

    /** A usage limit stops it, though a subagent may still work. */
    Limited("limited"),
    Failed("failed"),
    Crashed("crashed"),

    /** The computer or cagents went down while it worked. */
    CutOff("cut_off"),

    /** The computer lost touch with it, so nobody can say what it does. */
    NotConnected("not_connected"),
    Unknown("unknown");

    object Serializer : WireEnumSerializer<AgentStanding>("AgentStanding", entries, Unknown)
}

/** What a waiting session needs from the person, when its provider says. */
@Serializable(with = WaitingFor.Serializer::class)
enum class WaitingFor(override val wire: String) : WireEnum {
    Approval("approval"),
    Question("question"),
    Plan("plan"),
    Unknown("");

    object Serializer : WireEnumSerializer<WaitingFor>("WaitingFor", entries, Unknown)
}

/** A pending request in one line: the question, or the tool and what it acts on. */
@Serializable
data class RequestSummary(
    val kind: RequestKind = RequestKind.Unknown,
    val summary: String = "",
    /** Which request this is, the same until it is answered. */
    val id: String? = null,
    /** Answers this request, and no later one, from outside a watched conversation. */
    val token: String? = null,
    /** Answers that need nothing typed, such as allowing once. */
    val quick: List<QuickAnswer> = emptyList(),
)

/** One of a request's [RequestSummary.quick] answers: an action and the field answers it sends. */
@Serializable
data class QuickAnswer(
    val label: String = "",
    val action: String = "",
    val answers: List<QuickFieldAnswer> = emptyList(),
    /** Whether it turns the request down. */
    val declines: Boolean = false,
)

@Serializable
data class QuickFieldAnswer(val field: String, val values: List<String> = emptyList())

@Serializable
data class Agent(
    val id: String,
    val owner: AgentOwner = AgentOwner.Unknown,
    @SerialName("owner_lineage") val ownerLineage: String? = null,
    val run: RunState? = null,
)

@Serializable(with = AgentOwner.Serializer::class)
enum class AgentOwner(override val wire: String) : WireEnum {
    User("user"),
    Session("session"),
    Automation("automation"),
    Unknown("");

    object Serializer : WireEnumSerializer<AgentOwner>("AgentOwner", entries, Unknown)
}

@Serializable(with = RunState.Serializer::class)
enum class RunState(override val wire: String) : WireEnum {
    Accepted("accepted"),
    Running("running"),
    Waiting("waiting"),
    Succeeded("succeeded"),
    Failed("failed"),
    Cancelled("cancelled"),
    Interrupted("interrupted"),
    Unknown("");

    object Serializer : WireEnumSerializer<RunState>("RunState", entries, Unknown)
}

// ---------------------------------------------------------------------------
// Starting work
// ---------------------------------------------------------------------------

/** What a project offers a new agent, as `work.options` answers in its `start`. */
@Serializable
data class WorkOptions(
    /** In the desktop's order; empty when no provider can start. */
    val providers: List<StartProvider> = emptyList(),
    /** The provider the desktop would start on. */
    @SerialName("default_provider") val defaultProvider: String? = null,
    /** Why [defaultProvider] isn't the one chosen for new chats; absent when it is. */
    @SerialName("default_provider_replaced") val defaultProviderReplaced: String? = null,
    /** Whether `worktree.create` can make the project a worktree. */
    @SerialName("can_create_worktrees") val canCreateWorktrees: Boolean = false,
    /** The project's worktrees, by the names `channel.create` takes. */
    val worktrees: List<String> = emptyList(),
)

/** A provider a new agent can start on. */
@Serializable
data class StartProvider(
    /** As a session's [Session.provider] names it. */
    val id: String,
    val label: String = id,
    /** What it starts as; a surface this app doesn't know is [Surface.Unknown]. */
    val surfaces: List<Surface> = emptyList(),
    /** In its picker's order; empty when it takes none. */
    @SerialName("permission_modes") val permissionModes: List<PermissionMode> = emptyList(),
    /** The mode the desktop would start in, when there is one. */
    @SerialName("default_permission_mode") val defaultPermissionMode: String? = null,
    /** Why [defaultPermissionMode] isn't the one chosen for new chats; absent when it is. */
    @SerialName("permission_mode_replaced") val permissionModeReplaced: String? = null,
    /** Nothing it offers is as strict as the mode chosen, so a start has to name one. */
    @SerialName("must_choose_permission_mode") val mustChoosePermissionMode: Boolean = false,
    /** The model the desktop would start a new conversation on, by its ID; absent leaves it to the provider. */
    val model: String? = null,
    /** The reasoning effort the desktop would start [model] at, such as `high`; absent leaves it to the provider. */
    val reasoning: String? = null,
    /** Why [model] is absent though one was chosen for new chats; absent otherwise. */
    @SerialName("model_replaced") val modelReplaced: String? = null,
    /** The models it can start on; empty while the computer hasn't seen its list. */
    val models: List<ModelChoice> = emptyList(),
    /** The one of [models] it runs on when a start names none, where the provider says. */
    @SerialName("default_model") val defaultModel: String? = null,
    /** Its accounts on the computer, in the desktop's order; empty where there are fewer than two. */
    val accounts: List<StartAccount> = emptyList(),
    /** The account a start that names none runs and stays on; absent beside [accounts] when the computer picks one itself. */
    @SerialName("default_account") val defaultAccount: String? = null,
    /** The account the computer picks while it can take work; absent when it compares them. */
    @SerialName("preferred_account") val preferredAccount: String? = null,
) {
    /** What it can start with when the start names no account. */
    val offer: StartOffer
        get() = StartOffer(
            permissionModes, defaultPermissionMode, models, defaultModel, model, reasoning,
            permissionModeReplaced, mustChoosePermissionMode, modelReplaced,
        )
}

/** What an agent can start with, and what the desktop would start it with; each as in [StartProvider]. */
@Serializable
data class StartOffer(
    @SerialName("permission_modes") val permissionModes: List<PermissionMode> = emptyList(),
    @SerialName("default_permission_mode") val defaultPermissionMode: String? = null,
    val models: List<ModelChoice> = emptyList(),
    @SerialName("default_model") val defaultModel: String? = null,
    val model: String? = null,
    val reasoning: String? = null,
    @SerialName("permission_mode_replaced") val permissionModeReplaced: String? = null,
    @SerialName("must_choose_permission_mode") val mustChoosePermissionMode: Boolean = false,
    @SerialName("model_replaced") val modelReplaced: String? = null,
)

/** An account an agent can start on. */
@Serializable
data class StartAccount(
    val id: String,
    /** What the desktop calls it. */
    val label: String = id,
    /** Such as `Max 20x`. */
    val plan: String? = null,
    /** Absent when the computer has no figure for it. */
    val allowance: Allowance? = null,
    /** It has run out until its allowance resets. */
    val limited: Boolean = false,
    /** It needs signing in again on the computer. */
    @SerialName("signed_out") val signedOut: Boolean = false,
    /** Why no allowance is shown when the account is neither limited nor signed out; null when an allowance is shown or from an older computer. */
    @SerialName("usage_state") val usageState: AccountUsageState? = null,
    /** What an agent on it can start with, where that isn't the provider's own [StartProvider.offer]. */
    val offer: StartOffer? = null,
)

/** Why a [StartAccount] has no allowance figure to show. */
@Serializable(with = AccountUsageState.Serializer::class)
enum class AccountUsageState(override val wire: String) : WireEnum {
    /** The computer hasn't read its usage yet. */
    Unread("unread"),

    /** The computer couldn't read its usage. */
    Unavailable("unavailable"),

    /** Its provider doesn't report usage limits. */
    Unreported("unreported"),
    Unknown("");

    object Serializer : WireEnumSerializer<AccountUsageState>("AccountUsageState", entries, Unknown)
}

/** The limit an account is closest to, such as its week's. */
@Serializable
data class Allowance(
    val label: String = "",
    @SerialName("left_percent") val leftPercent: Int = 0,
    @SerialName("resets_at") val resetsAt: Long? = null,
)

// ---------------------------------------------------------------------------
// Work in progress
// ---------------------------------------------------------------------------

/** What the person could read, change or land; see docs/mobile-api.md#work-in-progress. */
@Serializable
data class Work(
    /** Every project the computer follows work in, even with none now. */
    val projects: List<WorkProject> = emptyList(),
    /** Last touched first. */
    val items: List<WorkItem> = emptyList(),
)

@Serializable
data class WorkProject(
    /** As [Project.id] names it. */
    val id: String,
    val name: String = "",
    /** Its branches or pull requests haven't been read once yet, so more may come. */
    val reading: Boolean = false,
    /** Why what is listed for it may be missing something or out of date. */
    val problem: String? = null,
)

/** A branch or a pull request, or a branch with its pull request. */
@Serializable
data class WorkItem(
    /** Names the item in requests; a branch keeps it when it gets a pull request. */
    val id: String,
    /** Its project, by [WorkProject.id]. */
    val project: String = "",
    /** The best name there is for the work. */
    val title: String = "",
    /** The first sentence written about what it does. */
    val summary: String? = null,
    /** Null for a pull request whose branch isn't on the computer. */
    val branch: String? = null,
    @SerialName("pull_request") val pullRequest: WorkPullRequest? = null,
    /** What its commits change, once the computer has measured it. */
    val size: WorkSize? = null,
    /** Files with changes not yet committed. */
    val uncommitted: Int = 0,
    /** The computer has commits that its pull request lacks. */
    val unpushed: Boolean = false,
    /** Unix milliseconds of the last change to it, to the minute. */
    @SerialName("touched_at") val touchedAt: Long? = null,
    /** Nothing has touched it for as long as the person's settings call stale. */
    val stale: Boolean = false,
    /** The sessions at work in its checkout, by [Session.id]. */
    val sessions: List<String> = emptyList(),
    /** What became of its open pull request's problems, once the computer has dealt with them. */
    @SerialName("sent_back") val sentBack: SentBack? = null,
    /**
     * What comes next for it, by the rule every view of the computer shares.
     * Null when nothing is under way and nothing waits; a computer that
     * predates it says it of no item.
     */
    @SerialName("next_step") val nextStep: NextStep? = null,
)

@Serializable
data class NextStep(
    val group: NextStepGroup = NextStepGroup.Unknown,
    /** Why it stands there; null when the item's other fields say so. */
    val reason: String? = null,
)

/** What a next step takes, in the order a list shows them. */
@Serializable(with = NextStepGroup.Serializer::class)
enum class NextStepGroup(override val wire: String) : WireEnum {
    NeedsYou("needs_you"),
    ReadyToMerge("ready_to_merge"),
    UnderWay("under_way"),
    Unknown("");

    object Serializer : WireEnumSerializer<NextStepGroup>("NextStepGroup", entries, Unknown)
}

/** Whether a pull request's problems went back to its agent, or why they wait for the person. */
@Serializable
data class SentBack(
    val text: String = "",
    @SerialName("needs_you") val needsYou: Boolean = false,
)

@Serializable
data class WorkSize(
    @SerialName("added_lines") val addedLines: Long = 0,
    @SerialName("removed_lines") val removedLines: Long = 0,
    val files: Long = 0,
)

/** What a list shows of a pull request. */
@Serializable
data class WorkPullRequest(
    val number: Long,
    val url: String = "",
    val state: PullRequestState = PullRequestState.Unknown,
    val draft: Boolean = false,
    /** Null without a decision. */
    val review: ReviewState? = null,
    /** Null when it has none. */
    val checks: CheckCounts? = null,
    /** It can't merge until someone resolves its conflicts. */
    val conflicts: Boolean = false,
    /** Unix milliseconds of its last change on GitHub, which puts what was read of it out of date. */
    @SerialName("updated_at") val updatedAt: Long? = null,
)

@Serializable(with = PullRequestState.Serializer::class)
enum class PullRequestState(override val wire: String) : WireEnum {
    Open("open"),
    Merged("merged"),
    Closed("closed"),
    Unknown("");

    object Serializer : WireEnumSerializer<PullRequestState>("PullRequestState", entries, Unknown)
}

@Serializable(with = ReviewState.Serializer::class)
enum class ReviewState(override val wire: String) : WireEnum {
    Approved("approved"),
    ChangesRequested("changes_requested"),

    /** The repository asks for a review it hasn't had. */
    Required("required"),
    Unknown("");

    object Serializer : WireEnumSerializer<ReviewState>("ReviewState", entries, Unknown)
}

@Serializable
data class CheckCounts(
    val passed: Int = 0,
    val failed: Int = 0,
    val pending: Int = 0,
    val cancelled: Int = 0,
    val skipped: Int = 0,
)

/** A pull request as GitHub has it now, as `work.pull_request` answers. */
@Serializable
data class PullRequestPage(
    val number: Long,
    val url: String = "",
    val title: String = "",
    /** GitHub-flavoured Markdown; empty when it has none. */
    val body: String = "",
    val state: PullRequestState = PullRequestState.Unknown,
    val draft: Boolean = false,
    val conflicts: Boolean = false,
    val review: ReviewState? = null,
    val author: String? = null,
    /** The branch it merges, and the one it merges into. */
    val head: String = "",
    val base: String = "",
    /** The commits it is about, for [Call.ReadWorkChanges]. */
    val range: String? = null,
    /** Those that failed first, then those still running. */
    val checks: List<Check> = emptyList(),
)

@Serializable
data class Check(
    val name: String = "",
    /** The workflow it belongs to, when it has one. */
    val workflow: String? = null,
    val state: CheckState = CheckState.Unknown,
    /** Where its log is. */
    val url: String? = null,
)

@Serializable(with = CheckState.Serializer::class)
enum class CheckState(override val wire: String) : WireEnum {
    Failed("failed"),
    Pending("pending"),
    Passed("passed"),
    Cancelled("cancelled"),
    Skipped("skipped"),
    Unknown("");

    object Serializer : WireEnumSerializer<CheckState>("CheckState", entries, Unknown)
}

/** What an item changes, as `work.changes` answers. */
@Serializable
data class WorkChanges(
    /** The commits [files] compares, for [Call.ReadWorkFile]; null when the item has none of its own. */
    val range: String? = null,
    /** Newest first, without merges. */
    val commits: List<WorkCommit> = emptyList(),
    /** It has older commits that [commits] leaves out. */
    @SerialName("more_commits") val moreCommits: Boolean = false,
    /** What the commits change, by path. */
    val files: List<FileChange> = emptyList(),
    /** What is changed in the checkout and not committed, by path. */
    val uncommitted: List<FileChange> = emptyList(),
    /** How many files the two lists leave out. */
    @SerialName("more_files") val moreFiles: Int = 0,
    /** How many of [moreFiles] aren't committed; null when none are left out, or an older computer doesn't say. */
    @SerialName("more_uncommitted") val moreUncommitted: Int? = null,
)

@Serializable
data class WorkCommit(
    val id: String,
    val subject: String = "",
    /** The message below the subject. */
    val body: String = "",
    val author: String = "",
    /** Unix milliseconds when it was committed. */
    val at: Long = 0,
)

/**
 * What can be done next with an item, as `work.next` answers; see
 * docs/mobile-api.md#committing-pushing-and-pull-requests. Each offer says
 * all that carrying it out would do.
 */
@Serializable
data class WorkNext(
    val commit: CommitOffer? = null,
    val push: BranchPush? = null,
    @SerialName("pull_request") val pullRequest: PullRequestOffer? = null,
    /** What stands in the way of the rest, for the person. */
    val blocked: String? = null,
)

@Serializable
data class CommitOffer(
    /** Names what is offered, for the request that carries it out. */
    val seen: String,
    val branch: String = "",
    val files: List<FileChange> = emptyList(),
    /** How many files [files] leaves out. */
    @SerialName("more_files") val moreFiles: Int = 0,
    /** Those staged, when they are only part of the changes: they can be committed alone. */
    val staged: List<FileChange> = emptyList(),
    /** In place of [staged] when they are too many to list. */
    @SerialName("first_staged") val firstStaged: FirstStaged? = null,
) {
    /** What a commit of only what is staged has; null when that isn't a choice. */
    val stagedAlone: FirstStaged? get() = firstStaged ?: FirstStaged(staged).takeIf { staged.isNotEmpty() }
}

@Serializable
data class FirstStaged(
    val files: List<FileChange> = emptyList(),
    /** How many files [files] leaves out. */
    @SerialName("more_files") val moreFiles: Int = 0,
)

@Serializable
data class BranchPush(
    /** As [CommitOffer.seen]. */
    val seen: String,
    val branch: String = "",
    /** What the remote lacks, newest first, without merges. */
    val commits: List<WorkCommit> = emptyList(),
    /** It lacks older commits that [commits] leaves out, or may do where nothing says what it has. */
    @SerialName("more_commits") val moreCommits: Boolean = false,
    /** How many older ones, without merges, where that is known. */
    @SerialName("earlier_commits") val earlierCommits: Int? = null,
    /** The remote's name on the computer, and where it is. */
    val remote: String = "",
    val address: String = "",
    @SerialName("remote_branch") val remoteBranch: String = "",
    /** The remote has no such branch yet. */
    val creates: Boolean = false,
)

@Serializable
data class PullRequestOffer(
    /** As [CommitOffer.seen]. */
    val seen: String,
    val repository: String = "",
    /** The branch it merges into, and the one it merges. */
    val base: String = "",
    val head: String = "",
    /** What its commits say, to begin with. */
    val title: String = "",
    val body: String = "",
)

/**
 * What merging a pull request would do, as `work.merge_question` answers; see
 * docs/mobile-api.md#merging.
 */
@Serializable
data class MergeOffer(
    /** As [CommitOffer.seen]. Null when [held] says why it can't be merged. */
    val seen: String? = null,
    val number: Long = 0,
    val title: String = "",
    val repository: String = "",
    /** The branch it merges, and the one it merges into. */
    val head: String = "",
    val base: String = "",
    /** The one commit of it that is merged. */
    val commit: String = "",
    /** What the repository's way of merging is called. */
    val verb: String = "Merge",
    /** What the commit it makes would say; null when its own commits go in as they are. */
    val message: MergeWords? = null,
    /** The lines crediting an AI that [message] goes without. */
    @SerialName("left_out") val leftOut: List<String> = emptyList(),
    /** What stands against merging it, which the person may do anyway. */
    val against: List<String> = emptyList(),
    /** Why it can't be merged now, and what to do about it. */
    val held: String? = null,
    /** Asking again may change that. */
    val again: Boolean = false,
    /** It is held because it was merged already. */
    val merged: Boolean = false,
)

/** What the commit a merge makes says. */
@Serializable
data class MergeWords(val title: String, val body: String = "")

/** What a step came to, in words for the person, and the [url] of a new pull request. */
@Serializable
data class WorkDone(val text: String = "", val url: String? = null)

/** How an item stands in the computer's steward queue; see docs/mobile-api.md#stewarding. */
@Serializable
data class Stewarding(
    /** Null for one that isn't in it. */
    val state: StewardState? = null,
    /** The same in the computer's words, with whether it is to be merged as well. */
    val text: String = "",
    /** Which automation takes it, that none does, or why it can't go on. */
    val notes: List<String> = emptyList(),
    /** Whether [Call.StewardWork] would queue it. */
    @SerialName("can_mark") val canMark: Boolean = false,
    /** Whether [Call.UnstewardWork] would take it off. */
    @SerialName("can_remove") val canRemove: Boolean = false,
)

@Serializable(with = StewardState.Serializer::class)
enum class StewardState(override val wire: String) : WireEnum {
    Queued("queued"),
    Running("running"),
    NeedsYou("needs_you"),
    Finished("finished"),
    Failed("failed"),
    Unknown("");

    object Serializer : WireEnumSerializer<StewardState>("StewardState", entries, Unknown)
}

// ---------------------------------------------------------------------------
// Conversations
// ---------------------------------------------------------------------------

@Serializable
data class ConversationUpdate(
    val session: String,
    val reset: Boolean = false,
    val state: ConversationState = ConversationState(),
    val order: List<String>? = null,
    val items: List<Item> = emptyList(),
    val appends: List<TextAppend> = emptyList(),
    @SerialName("read_checkpoint") val readCheckpoint: String? = null,
    /** Sent with a reset and when it changes; otherwise the last one holds. */
    val catalog: Catalog? = null,
)

/** What a conversation offers to switch to and run, or, of its commands and skills, what a new one can begin with. */
@Serializable
data class Catalog(
    val models: List<ModelChoice> = emptyList(),
    @SerialName("permission_modes") val permissionModes: List<PermissionMode> = emptyList(),
    val commands: List<SlashCommand> = emptyList(),
    val skills: List<Skill> = emptyList(),
)

@Serializable
data class ModelChoice(
    val id: String,
    val label: String = id,
    val reasoning: List<String> = emptyList(),
    /** The one of [reasoning] it runs at unless another is chosen, where the provider says. */
    @SerialName("default_reasoning") val defaultReasoning: String? = null,
    /** The [id] of the alias in the same list that this dated model repeats under the same name. */
    val repeats: String? = null,
)

@Serializable
data class PermissionMode(val id: String, val label: String = id, val description: String = "")

/** A provider command, named without its `/`. */
@Serializable
data class SlashCommand(val name: String, val description: String = "")

/** A skill, loaded by a message that starts with its [invocation]. */
@Serializable
data class Skill(val name: String, val description: String = "", val invocation: String = "")

@Serializable
data class TextAppend(
    val id: String,
    /** The held text's length in UTF-16 code units, which is what a Kotlin String counts. */
    val offset: Long,
    val text: String,
    val at: Long? = null,
)

/** The ID of the system item that ends a conversation whose newest items are left out. */
const val NEWER_ITEMS = "cagents:newer-messages"

@Serializable
data class ConversationState(
    val title: String? = null,
    val activity: Activity = Activity.Unknown,
    /** As [Session.background]. */
    val background: String? = null,
    /** As [Session.standing], of what the conversation itself shows. */
    val standing: AgentStanding? = null,
    val busy: Boolean = false,
    val ready: Boolean = false,
    @SerialName("can_attach_image") val canAttachImage: Boolean = false,
    val exited: Boolean = false,
    val error: String? = null,
    @SerialName("read_only") val readOnly: String? = null,
    @SerialName("has_earlier") val hasEarlier: Boolean = false,
    /** Whether newer items than the last one exist: [NEWER_ITEMS] stands for them. */
    @SerialName("has_later") val hasLater: Boolean = false,
    @SerialName("loading_earlier") val loadingEarlier: Boolean = false,
    val model: String? = null,
    val requests: List<PendingRequest> = emptyList(),
    val queued: List<QueuedMessage> = emptyList(),
    val plan: List<PlanStep> = emptyList(),
    val subagents: List<Subagent> = emptyList(),
    /** Absent from a computer without [Feature.QueueControl]. */
    val controls: Controls? = null,
    @SerialName("send_now") val sendNow: SendNow? = null,
    val reasoning: String? = null,
    @SerialName("permission_mode") val permissionMode: String? = null,
    @SerialName("fast_mode") val fastMode: FastMode? = null,
    /** How a settled conversation's last turn ended; absent while it works. Sent under [Feature.StepTitles]. */
    val finished: TurnEnd? = null,
    /** Newest work in the last exchange, in Unix milliseconds, when at rest with no observed finish. Absent on older computers. */
    @SerialName("last_active") val lastActive: Long? = null,
)

/** What closes a settled transcript, as the desktop's "Finished 5 min ago": [at] is Unix milliseconds. */
@Serializable
data class TurnEnd(val outcome: TurnOutcome = TurnOutcome.Unknown, val at: Long? = null)

@Serializable(with = TurnOutcome.Serializer::class)
enum class TurnOutcome(override val wire: String) : WireEnum {
    Finished("finished"),

    /** An ordinary finish beside an error that still stands. */
    FinishedWithError("finished_with_error"),

    /** The person stopped it. */
    Stopped("stopped"),
    Failed("failed"),

    /** Ended without its provider saying how; also what a value from a newer server reads as. */
    Unknown("unknown");

    object Serializer : WireEnumSerializer<TurnOutcome>("TurnOutcome", entries, Unknown)
}

/** What the provider does with what the person writes while a turn runs. */
@Serializable
data class Controls(
    val steer: Boolean = false,
    val queue: Boolean = false,
    @SerialName("remove_queued") val removeQueued: Boolean = false,
    /** Send now can be asked for at this moment: into the turn, or for a queue held after a stop. */
    @SerialName("send_queued_now") val sendQueuedNow: Boolean = false,
    /** The history can be summarised between turns. */
    val compact: Boolean = false,
)

@Serializable(with = SendNow.Serializer::class)
enum class SendNow(override val wire: String) : WireEnum {
    Requested("requested"),
    Delivering("delivering"),
    Stopped("stopped"),
    Declined("declined"),
    Unknown("");

    object Serializer : WireEnumSerializer<SendNow>("SendNow", entries, Unknown)
}

@Serializable
data class FastMode(
    val state: FastModeState = FastModeState.Unknown,
    /** Why only the provider can turn it on, in words for the person; it can still be turned off. */
    @SerialName("disabled_reason") val disabledReason: String? = null,
)

@Serializable(with = FastModeState.Serializer::class)
enum class FastModeState(override val wire: String) : WireEnum {
    Off("off"),
    On("on"),

    /** On, but resting after heavy use. */
    Cooldown("cooldown"),
    Unknown("");

    object Serializer : WireEnumSerializer<FastModeState>("FastModeState", entries, Unknown)
}

@Serializable
data class QueuedMessage(
    val id: String,
    val text: String = "",
    /** The names of files that go with it; [text] names its images itself. */
    val files: List<String> = emptyList(),
    /** Already with the agent, which reads it at its next step: it can't be removed. */
    @SerialName("with_agent") val withAgent: Boolean = false,
    /** Absent on older computers. Independent of whether the agent already has the message. */
    val timing: QueueTiming? = null,
)

@Serializable(with = QueueTiming.Serializer::class)
enum class QueueTiming(override val wire: String) : WireEnum {
    NextStep("next_step"),
    NextTurn("next_turn"),
    AfterCompaction("after_compaction"),
    Held("held"),
    Unknown("");

    object Serializer : WireEnumSerializer<QueueTiming>("QueueTiming", entries, Unknown)
}

@Serializable
data class PlanStep(val text: String = "", val status: PlanStatus = PlanStatus.Unknown)

@Serializable(with = PlanStatus.Serializer::class)
enum class PlanStatus(override val wire: String) : WireEnum {
    Pending("pending"),
    Active("active"),
    Done("done"),
    Unknown("");

    object Serializer : WireEnumSerializer<PlanStatus>("PlanStatus", entries, Unknown)
}

@Serializable
data class Subagent(
    val id: String,
    val kind: String = "",
    val description: String = "",
    val status: ToolStatus = ToolStatus.Unknown,
    val waiting: Boolean = false,
)

@Serializable
data class PendingRequest(
    val id: String,
    val kind: RequestKind = RequestKind.Unknown,
    val title: String = "",
    val description: String = "",
    val fields: List<RequestField> = emptyList(),
    /** There is no implicit default: an approval is given only by choosing one. */
    val actions: List<Choice> = emptyList(),
    /** What an approval asks, taken apart; null from a computer that sends only [description]. */
    val parts: RequestParts? = null,
)

/**
 * What an approval asks, in parts to lay out. Every string is plain text. The
 * patch is only in the request's description, as its fenced block.
 */
@Serializable
data class RequestParts(
    /** Who asks and what for, as `Codex wants to run a command`. */
    val heading: String = "",
    /** Why, in the agent's own words. */
    val reason: String = "",
    /** The command to run, or a tool's input, exactly as asked. */
    val literal: String = "",
    /** The path of each file it would change. */
    val files: List<String> = emptyList(),
    /** What else would happen that the command or the patch doesn't show, a sentence each. */
    val notes: List<String> = emptyList(),
    val details: List<RequestDetail> = emptyList(),
    /** What of the request can't be shown, as a sentence. */
    val unshown: String = "",
    /** The action that allows the least, which comes first. */
    val allows: String? = null,
    /** The same action, when it may be drawn as the main answer; none may be when this is null. */
    val main: String? = null,
    /** The action that refuses this request and nothing more. */
    val refuses: String? = null,
)

/** A fact about a request, with the name that sets it apart. */
@Serializable
data class RequestDetail(
    val label: String,
    /** One value to a line. */
    val value: String,
)

@Serializable(with = RequestKind.Serializer::class)
enum class RequestKind(override val wire: String) : WireEnum {
    Approval("approval"),
    Question("question"),
    Consent("consent"),
    Unknown("");

    object Serializer : WireEnumSerializer<RequestKind>("RequestKind", entries, Unknown)
}

@Serializable
data class RequestField(
    val id: String,
    val label: String = "",
    val description: String = "",
    /** Offered values; free text when empty. */
    val choices: List<Choice> = emptyList(),
    val multiple: Boolean = false,
    val secret: Boolean = false,
    val initial: String = "",
    /**
     * The answer is one of [choices] and nothing else. Only meaningful under
     * [Feature.TypedAnswers]: without it, a field with choices takes only them.
     */
    @SerialName("choices_only") val choicesOnly: Boolean = false,
)

@Serializable
data class Choice(
    val id: String,
    val label: String = "",
    val description: String = "",
    /** The action also takes a note to the agent, such as why it is denied. Under [Feature.ActionNotes]. */
    val note: Boolean = false,
)

/**
 * The longest line the app may send a computer serving [Feature.MultipleImages],
 * newline excluded; one from before it takes 1 MiB, enough for one photo.
 */
const val MAX_CLIENT_LINE_BYTES = 4 * 1024 * 1024

/** The largest PNG the app may send. */
const val MAX_UPLOAD_IMAGE_BYTES = 512 * 1024

/** The most photos one message may carry, under [Feature.MultipleImages]; one without it. */
const val MAX_UPLOAD_IMAGES = 5

/** The longest text a message with photos may carry, in UTF-8 bytes. */
const val MAX_IMAGE_TEXT_BYTES = 64 * 1024

/** The longest photo name the app may send, in UTF-8 bytes. */
const val MAX_IMAGE_NAME_BYTES = 256

/** The most files one message may carry beside its photos, under [Feature.AttachFiles]. */
const val MAX_UPLOAD_FILES = 5

/** The largest file the app may send. */
const val MAX_UPLOAD_FILE_BYTES = 32 * 1024 * 1024L

/** The most bytes the files of one message may hold together. */
const val MAX_STAGED_BYTES = 64 * 1024 * 1024L

/** The most bytes of a file one [Call.StageFile] carries, before base64. */
const val MAX_FILE_PART_BYTES = 256 * 1024

/** The longest file name the app may send, in UTF-8 bytes. */
const val MAX_FILE_NAME_BYTES = 255
const val MAX_DOWNLOAD_IMAGE_BYTES = 8 * 1024 * 1024

@Serializable(with = DetailKind.Serializer::class)
enum class DetailKind(override val wire: String) : WireEnum {
    Output("output"),
    Diff("diff"),
    Image("image"),

    /** There is nothing to read here; [DetailPage.text] says why. */
    Note("note"),
    Unknown("");

    object Serializer : WireEnumSerializer<DetailKind>("DetailKind", entries, Unknown)
}

@Serializable
data class DetailPage(
    val kind: DetailKind,
    val next: String? = null,
    val text: String = "",
    val patches: List<DiffPart> = emptyList(),
    val base64: String = "",
)

@Serializable
data class DiffPart(val item: String, val offset: Long, val text: String)

data class ImageAttachment(val name: String, val pngBase64: String)

// ---------------------------------------------------------------------------
// Transcript items
// ---------------------------------------------------------------------------

/** A transcript item; [body] holds what its `kind` carries. See [ItemSerializer]. */
@Serializable(with = ItemSerializer::class)
data class Item(
    val id: String,
    val role: Role,
    val body: ItemBody,
    val startedAt: Long? = null,
    val at: Long? = null,
    /** What the desktop's row for this step says; absent for text and deliveries. Sent under [Feature.StepTitles]. */
    val step: StepTitle? = null,
    /** What the images in an agent's text are, or the image an image item is. Sent under [Feature.Pictures]. */
    val pictures: List<Picture> = emptyList(),
)

/** A picture an [Item] shows, read with [Call.ReadDetail]'s `picture`. */
@Serializable
data class Picture(
    val id: String,
    /** The image's address in the item's text, as written there; empty for an image item's own. */
    val address: String = "",
    /** Its size in pixels as it shows; 0 when the computer couldn't tell. */
    val width: Int = 0,
    val height: Int = 0,
    /** Changes when the file does. */
    val version: String = "",
    /** The file was written again after the text that shows it. */
    val changed: Boolean = false,
    /** Why there is nothing to load, for the person. */
    val unavailable: String? = null,
)

/**
 * A step as the desktop's row names it, "[verb] [label]" ("Read src/report.rs"),
 * and what it counts as in its group's summary: [count] of [tally].
 * [path] says the label is the path of the one file it acted on.
 */
@Serializable
data class StepTitle(
    val verb: String = "",
    val label: String = "",
    val path: Boolean = false,
    val tally: StepTally = StepTally.Unknown,
    val count: Int = 1,
)

@Serializable(with = StepTally.Serializer::class)
enum class StepTally(override val wire: String) : WireEnum {
    /** Changed files, counted by path. */
    Edit("edit"),

    /** An edit still describing itself. */
    Preparing("preparing"),
    Run("run"),

    /** Files read. */
    Read("read"),
    Search("search"),
    List("list"),

    /** A web search. */
    Web("web"),
    Tool("tool"),
    Skill("skill"),

    /** Context added to the conversation. */
    Context("context"),

    /** An image viewed. */
    Image("image"),

    /** A kind from a newer server; count it as a tool. */
    Unknown("");

    object Serializer : WireEnumSerializer<StepTally>("StepTally", entries, Unknown)
}

@Serializable(with = Role.Serializer::class)
enum class Role(override val wire: String) : WireEnum {
    User("user"),
    Assistant("assistant"),
    System("system"),
    Unknown("");

    object Serializer : WireEnumSerializer<Role>("Role", entries, Unknown)
}

sealed interface ItemBody {
    @Serializable
    data class Text(
        val text: String = "",
        /** The model's reasoning rather than what it said. */
        val thinking: Boolean = false,
        /** Narration while the turn works, rather than its answer. */
        val commentary: Boolean = false,
        /** Local identity shared by text produced from the same series of validated appends. */
        @Transient val appendOrigin: Any? = null,
    ) : ItemBody

    @Serializable
    data class Command(
        val label: String = "",
        val command: String = "",
        val action: CommandAction = CommandAction.Unknown,
        val status: ToolStatus = ToolStatus.Unknown,
        @SerialName("exit_code") val exitCode: Int? = null,
        @SerialName("duration_ms") val durationMs: Long? = null,
        val output: String = "",
        val clipped: Boolean = false,
    ) : ItemBody

    @Serializable
    data class Changes(
        val files: List<FileChange> = emptyList(),
        val status: ToolStatus = ToolStatus.Unknown,
    ) : ItemBody

    @Serializable
    data class WebSearch(
        val query: String = "",
        val results: List<SearchResult> = emptyList(),
    ) : ItemBody

    @Serializable
    data class Tool(
        val name: String = "",
        val input: String = "",
        val output: String = "",
        val clipped: Boolean = false,
        @SerialName("output_clipped") val outputClipped: Boolean = false,
        val status: ToolStatus = ToolStatus.Unknown,
    ) : ItemBody

    @Serializable
    data class Image(val description: String = "", val available: Boolean = false) : ItemBody

    @Serializable
    data class Delivery(
        val delivery: DeliveryKind = DeliveryKind.Unknown,
        val from: String = "",
        /** Tells two senders of one name apart; never shown. A message's short session ID, or a report's task ID. */
        val sender: String = "",
        val summary: String = "",
        val body: String = "",
        val clipped: Boolean = false,
    ) : ItemBody {
        /**
         * Whether it says that an agent or a background command failed, by
         * the headings the computer gives those, which the desktop reads too
         * (`delivery_outcome` in chat_ui/view/turn_view.rs). The desktop
         * then says how a listed agent stands now; here the heading stays as
         * it was sent, and this agrees with it. What another agent says of a
         * failure in its own words is only a message, and what a monitor
         * saw is only an event.
         */
        val reportsFailure: Boolean
            get() {
                if (summary.startsWith("Monitor event: ")) return false
                val ofAgent = delivery == DeliveryKind.Report || delivery == DeliveryKind.Notice
                return ofAgent && from.isEmpty() && AGENT_FAILED.matches(summary) ||
                    delivery == DeliveryKind.Notice && COMMAND_FAILED.matches(summary)
            }

        /**
         * The heading the desktop gives it (`delivery_heading` in src/chat.rs):
         * a named sender leads, as in `Message from tester: Suite passes`; an
         * unnamed one is described by its own summary, such as
         * `Agent "Review" finished`, or else as another agent. A summary that
         * repeats the body says nothing. [agents] names those the conversation
         * lists by their IDs, for a sender that gives no name but its address.
         */
        fun heading(agents: Map<String, String> = emptyMap()): String {
            val summary = summary.takeUnless { body.isNotBlank() && it.trim() == body.trim() }.orEmpty()
            val named = agents[sender]?.takeIf { it.isNotEmpty() && summary.isEmpty() && (from.isEmpty() || from == sender) }
            val from = named ?: from
            val verb = when (delivery) {
                DeliveryKind.Report -> "Report from"
                DeliveryKind.Message -> "Message from"
                DeliveryKind.Notice, DeliveryKind.Unknown -> ""
            }
            return when {
                summary.isNotEmpty() && (verb.isEmpty() || from.isEmpty()) -> summary
                verb.isEmpty() -> "Background work changed state"
                summary.isNotEmpty() -> "$verb $from: $summary"
                else -> "$verb ${from.ifEmpty { "another agent" }}"
            }
        }
    }

    /** A kind this app doesn't know, from a newer server; shown as a placeholder. */
    data class Unknown(val kind: String) : ItemBody
}

/** How the computer heads the end of an agent's or a workflow's work, and of a background command, that failed. */
private val AGENT_FAILED = Regex("""(Agent|Workflow) (.* )?failed""")
private val COMMAND_FAILED = Regex("""(Background command |.* · )failed( \(exit -?\d+\))?""")

@Serializable(with = ToolStatus.Serializer::class)
enum class ToolStatus(override val wire: String) : WireEnum {
    Running("running"),
    Succeeded("succeeded"),
    Failed("failed"),
    Denied("denied"),
    Stopped("stopped"),
    /** Stopped with background work of its own still running. */
    Waiting("waiting"),
    /** Superseded, with nothing left to wait for. */
    Ended("ended"),
    Unknown("");

    object Serializer : WireEnumSerializer<ToolStatus>("ToolStatus", entries, Unknown)
}

@Serializable(with = CommandAction.Serializer::class)
enum class CommandAction(override val wire: String) : WireEnum {
    Run("run"),
    Read("read"),
    Search("search"),
    List("list"),
    Unknown("");

    object Serializer : WireEnumSerializer<CommandAction>("CommandAction", entries, Unknown)
}

@Serializable
data class FileChange(
    val path: String,
    val change: ChangeKind = ChangeKind.Unknown,
    val from: String? = null,
    @SerialName("added_lines") val addedLines: Long = 0,
    @SerialName("removed_lines") val removedLines: Long = 0,
    /**
     * The first changed lines, as the desktop's edit card shows them: each led by `+` or `-`,
     * dedented, with an empty string between hunks. Sent under [Feature.StepTitles].
     */
    val preview: List<String> = emptyList(),
)

@Serializable(with = ChangeKind.Serializer::class)
enum class ChangeKind(override val wire: String) : WireEnum {
    Added("added"),
    Deleted("deleted"),
    Updated("updated"),
    Renamed("renamed"),
    Unknown("");

    object Serializer : WireEnumSerializer<ChangeKind>("ChangeKind", entries, Unknown)
}

@Serializable
data class SearchResult(val title: String = "", val url: String = "")

@Serializable(with = DeliveryKind.Serializer::class)
enum class DeliveryKind(override val wire: String) : WireEnum {
    Report("report"),
    Message("message"),
    Notice("notice"),
    Unknown("");

    object Serializer : WireEnumSerializer<DeliveryKind>("DeliveryKind", entries, Unknown)
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

@Serializable
data class NoticeList(val notices: List<Notice> = emptyList())

@Serializable
data class Notice(
    val id: String,
    val kind: NoticeKind = NoticeKind.Unknown,
    val asks: Boolean = kind.legacyAsks,
    val title: String = "",
    val session: String? = null,
    val conversation: String? = null,
    val preview: String? = null,
    val request: RequestKind? = null,
    val provider: String? = null,
)

@Serializable(with = NoticeKind.Serializer::class)
enum class NoticeKind(override val wire: String) : WireEnum {
    Succeeded("succeeded"),
    Failed("failed"),
    Cancelled("cancelled"),
    Waiting("waiting"),
    ReviewRequested("review_requested"),
    Interrupted("interrupted"),
    MessageReceived("message_received"),
    AutomationPaused("automation_paused"),
    AutomationBlocked("automation_blocked"),
    NotResumed("not_resumed"),
    Unknown("");

    /** Classification for bridges that omit `asks`. */
    internal val legacyAsks: Boolean
        get() = when (this) {
            Waiting, ReviewRequested, MessageReceived, AutomationPaused, AutomationBlocked -> true
            else -> false
        }

    object Serializer : WireEnumSerializer<NoticeKind>("NoticeKind", entries, Unknown)
}

// ---------------------------------------------------------------------------
// Saved conversations
// ---------------------------------------------------------------------------

/**
 * What [Call.SearchHistory] found, the best match first, or the newest.
 * [more] matched than these and those skipped. While [reading], the computer
 * hasn't read all its histories yet, and asking again may find more.
 */
@Serializable
data class SavedConversations(
    val conversations: List<SavedConversation> = emptyList(),
    val more: Boolean = false,
    val reading: Boolean = false,
    /** Why what was said wasn't all looked through; null when it was, or from a computer that doesn't say. */
    val unsearched: Unsearched? = null,
)

/** Why a search may have missed what matches. Each passes, so asking again after a pause may find more. */
@Serializable(with = Unsearched.Serializer::class)
enum class Unsearched(override val wire: String) : WireEnum {
    /** Much of what was said is still to be read for the first time, which can take many minutes. */
    Reading("reading"),

    /** Only the latest is still to be read, which takes a moment. */
    Latest("latest"),

    /** Some of it couldn't be read or searched. */
    Partly("partly"),

    /** None of it could be searched. */
    Failed("failed"),
    Unknown("");

    object Serializer : WireEnumSerializer<Unsearched>("Unsearched", entries, Unknown)
}

/** A conversation a provider keeps in its history on the computer. */
@Serializable
data class SavedConversation(
    /** Names it to [Call.ResumeConversation]. */
    val id: String,
    val provider: String,
    @SerialName("provider_label") val providerLabel: String,
    val title: String = "",
    /** The open project it ran in, by name and by [Project.id]. */
    val project: String = "",
    @SerialName("project_id") val projectId: String = "",
    val worktree: String? = null,
    /** The Git branch it was last on. */
    val branch: String? = null,
    @SerialName("updated_at") val updatedAt: Long = 0,
    /** Messages the person wrote and replies the provider gave. */
    val messages: Int = 0,
    /** The model it last ran on, as people call it, such as `Opus 5.6`. */
    val model: String? = null,
    @SerialName("last_prompt") val lastPrompt: String? = null,
    @SerialName("last_reply") val lastReply: String? = null,
    /** What was said around a word searched for that the title and place don't show. */
    val passage: String? = null,
    /** The session that has it open. One the computer doesn't list has stopped; [Call.ReopenConversation] reopens it, unless [unavailable] says why not. */
    val session: String? = null,
    /** Why it can't go on; with [session], why it can't once that session has stopped. */
    val unavailable: String? = null,
)

// ---------------------------------------------------------------------------
// Accounts and usage limits
// ---------------------------------------------------------------------------

/**
 * The computer's accounts, from the readings it already has: asking for them
 * asks no provider. [readAt], in Unix milliseconds on the computer's clock,
 * is when it answered, which the other moments here are on too.
 */
@Serializable
data class Accounts(
    @SerialName("read_at") val readAt: Long,
    /** Which version of the account list this is, for [Call.SetDefaultAccount]; null where a default can't be chosen from here. */
    val revision: Long? = null,
    /** The providers with an account, in the desktop's order. */
    val providers: List<AccountProvider> = emptyList(),
)

@Serializable
data class AccountProvider(
    /** As [Session.provider] names it. */
    val id: String,
    val label: String,
    /** Nobody chose a default account, so new work goes to whichever has the most room. */
    val automatic: Boolean = false,
    /** The provider doesn't say what its accounts have left. */
    val unreported: Boolean = false,
    /** New shell terminals run as the default account too, not only new agents. */
    val shells: Boolean = false,
    val accounts: List<AccountUsage> = emptyList(),
)

@Serializable
data class AccountUsage(
    /** The person's name for it, else the address it is signed in as. */
    val name: String,
    val plan: String? = null,
    /** The person chose it for new work. */
    val default: Boolean = false,
    val state: AccountState = AccountState.Unknown,
    /** Why it couldn't be read, or has nothing to spend, for the person. */
    val detail: String? = null,
    /** When a [AccountState.Limited] account can take work again, where that is known. */
    @SerialName("back_at") val backAt: Long? = null,
    /** When it was last read. */
    @SerialName("observed_at") val observedAt: Long? = null,
    /** The reading is too old to be taken as how things are now. */
    val stale: Boolean = false,
    val windows: List<UsageWindow> = emptyList(),
    /** Paid use beyond the plan's limits, such as `$4.20 of $50 used`. */
    val extra: String? = null,
    /** Names it to [Call.SetDefaultAccount]; null when it can't be the default. */
    val id: String? = null,
    /** Stands for who it is signed in as, for [Call.SetDefaultAccount]: [id] stays as it is when someone else signs in. */
    val login: String? = null,
)

@Serializable(with = AccountState.Serializer::class)
enum class AccountState(override val wire: String) : WireEnum {
    Ok("ok"),

    /** Out of usage. */
    Limited("limited"),
    SignedOut("signed_out"),

    /** The computer couldn't read it. */
    Unavailable("unavailable"),

    /** The computer hasn't read it yet. */
    Unread("unread"),
    Unknown("");

    object Serializer : WireEnumSerializer<AccountState>("AccountState", entries, Unknown)
}

/** One of an account's limits, such as `Weekly`. */
@Serializable
data class UsageWindow(
    val label: String,
    @SerialName("left_percent") val leftPercent: Int,
    @SerialName("resets_at") val resetsAt: Long? = null,
    /** It has reset since [leftPercent] was read, so that no longer holds. */
    val refilled: Boolean = false,
)

/** The usage limit that stopped a session's agent. */
@Serializable
data class SessionLimit(
    @SerialName("resets_at") val resetsAt: Long? = null,
    /** When the provider said it resets, in its own words, where the computer can't tell the moment. */
    val reset: String? = null,
    /** Whether the conversation goes on by itself once there is usage again. */
    @SerialName("goes_on") val goesOn: Boolean = false,
)

/** How a conversation that ran out of usage goes on. */
@Serializable
data class LimitWait(
    val state: LimitWaitState = LimitWaitState.Unknown,
    /** When it can go on, where that is known. */
    val until: Long? = null,
    /** [until] has passed, by the computer's clock. */
    val back: Boolean = false,
    /** It waits for its own account alone; otherwise for whichever of the provider's has usage first. */
    val own: Boolean = false,
    /** The account it waits for, where the person named it and this phone may start work. */
    val account: String? = null,
    /** Every account of its provider was read as out of usage; otherwise one may not have been read. */
    @SerialName("all_out") val allOut: Boolean = false,
)

@Serializable(with = LimitWaitState.Serializer::class)
enum class LimitWaitState(override val wire: String) : WireEnum {
    /** It goes on by itself. */
    Waiting("waiting"),

    /** The person said it doesn't. */
    Ended("ended"),

    /** Usage has been back for so long that the person starts it. */
    Overdue("overdue"),

    /** It may have been asked to go on already, so the person looks first. */
    Unsure("unsure"),
    Unknown("");

    object Serializer : WireEnumSerializer<LimitWaitState>("LimitWaitState", entries, Unknown)
}

/** What the person decides about a [LimitWait]. */
enum class LimitWaitChange(val wire: String) {
    /** It stays stopped until they say otherwise. */
    Stop("stop"),

    /** It goes on by itself again. */
    Again("again"),

    /** It goes on now. */
    Start("start"),
}
