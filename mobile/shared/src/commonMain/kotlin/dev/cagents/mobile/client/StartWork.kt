package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.AccountUsageState
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.PermissionMode
import dev.cagents.mobile.protocol.StartAccount
import dev.cagents.mobile.protocol.StartOffer
import dev.cagents.mobile.protocol.StartProvider
import dev.cagents.mobile.protocol.Surface
import dev.cagents.mobile.protocol.WorkOptions
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json

// Starting work from the phone, as the desktop's new chat does:
// see docs/mobile-api.md#starting-work.

/** What `session.start` answered: the agent it started, and its session once the computer has one. */
data class StartedAgent(val agent: String, val session: String? = null)

/** Where a new agent starts. */
@Serializable
sealed interface StartPlace {
    /** A new channel in [project], named [title] or, when blank, by its first conversation. */
    @Serializable
    @SerialName("new_channel")
    data class NewChannel(val project: String, val title: String, val checkout: Checkout) : StartPlace

    /** A channel the computer lists already. */
    @Serializable
    @SerialName("in_channel")
    data class InChannel(val channel: String) : StartPlace
}

/** Which checkout of its project a new channel works in. */
@Serializable
sealed interface Checkout {
    @Serializable
    @SerialName("main")
    data object Main : Checkout

    /** One of the project's worktrees, by the name `work.options` lists it under. */
    @Serializable
    @SerialName("worktree")
    data class Worktree(val name: String) : Checkout

    /** A worktree made for it on the new [branch]. */
    @Serializable
    @SerialName("new_worktree")
    data class NewWorktree(val branch: String) : Checkout
}

/**
 * One press of Start: where, as what, on which provider and account, in
 * which mode and on which model and reasoning, with what first message. Each
 * of [permissionMode], [model] and [reasoning] is what the sheet showed;
 * absent is the provider's own default, never what the computer remembers.
 * Without an [account] the computer picks one. A chat's first message can
 * carry [images] and [files], and [prompt] is never blank; see [firstPrompt].
 */
data class StartRequest(
    val place: StartPlace,
    val surface: Surface,
    val provider: String,
    val permissionMode: String?,
    val prompt: String,
    val model: String? = null,
    val reasoning: String? = null,
    val account: String? = null,
    val images: List<ImageAttachment> = emptyList(),
    val files: List<OutgoingFile> = emptyList(),
)

/** The words a first message goes with: the person's [text], or what goes with it by name when they wrote none. */
fun firstPrompt(text: String, images: List<ImageAttachment>, files: List<OutgoingFile>): String =
    text.ifBlank { (images.map { it.name } + files.map { it.name }).joinToString(", ") }

/** What a start made: the channel the agent is in, and the agent. */
@Serializable
data class Started(val channel: String, val agent: String, val session: String?)

/** The request a start was making when it failed. */
enum class StartStep { Files, Worktree, Channel, Agent }

/** A start failed at [step]; [cause] is the [RequestFailed] or [ConnectionLost] that ended it. */
class StartFailed(val step: StartStep, override val cause: Exception) : Exception(cause.message, cause) {
    /**
     * Whether the computer may have done it: its answer was lost. Starting
     * again with the same [WorkStarter] finds out without doing it twice.
     */
    val uncertain: Boolean
        get() = step != StartStep.Files && mayHaveBeenDone(cause)
}

/** What a start's agent is, apart from its first message. */
@Serializable
data class AgentChoice(
    val surface: Surface,
    val provider: String,
    val permissionMode: String? = null,
    val model: String? = null,
    val reasoning: String? = null,
    val account: String? = null,
)

/** What [this] start's agent is, apart from its first message. */
val StartRequest.agent: AgentChoice
    get() = AgentChoice(surface, provider, permissionMode, model, reasoning, account)

/**
 * What a [WorkStarter] holds between presses of Start, small enough to keep
 * with the sheet when the system ends the app: what it has made, the IDs it
 * minted, and what it may have made and so must ask for again as it was.
 */
@Serializable
data class StartMemory(
    /** The worktrees made, by project and branch. */
    val worktrees: List<MadeWorktree> = emptyList(),
    val channel: HeldChannel? = null,
    /** The agent's idempotency key, for the start it was minted for. */
    val agentKey: AgentKey? = null,
    /** Where the agent starts, once a worktree or channel may have been made for it. */
    val place: StartPlace.NewChannel? = null,
    /** The agent asked for, while it may have started. */
    val agent: AgentChoice? = null,
    /**
     * Whether a request to make the worktree or channel, or to start the
     * agent, lost its answer: the computer may have done it, so until a
     * start succeeds, a later refusal doesn't free the place or the agent.
     */
    val placeUnsure: Boolean = false,
    /** Whether a request to start [agent] lost its answer; see [placeUnsure]. */
    val agentUnsure: Boolean = false,
    /**
     * What started, once it has: kept until the sheet closes, so a start that
     * succeeded while the app was in the background, before Android ended it,
     * is followed rather than offered again.
     */
    val started: Started? = null,
) {
    @Serializable
    data class MadeWorktree(val project: String, val branch: String, val name: String)

    /** The new channel's ID, minted once for its project and checkout; [made] once the computer has it. */
    @Serializable
    data class HeldChannel(val project: String, val checkout: Checkout, val id: String, val made: Boolean = false)

    /**
     * [key] is for starting [agent] in [channel] with the first message
     * [prompt] fingerprints: its length and hash, and those of what goes
     * with it, which keeps a long message out of what is saved.
     */
    @Serializable
    data class AgentKey(val channel: String, val agent: AgentChoice, val prompt: String, val key: String)

    /** The channel made, once it has been: its name and checkout can no longer change. */
    val madeChannel: String? get() = channel?.takeIf { it.made }?.id

    /** Whether the person's choices of where the agent starts are fixed: it is asked for again as it was. */
    val placeFixed: Boolean get() = place != null

    /** Whether what starts is fixed: the agent may have started, so it is asked for again as it was. */
    val agentFixed: Boolean get() = agent != null

    /**
     * Whether [text], with [images] and [files], isn't the first message the agent that may have
     * started was asked for, as when the app was ended before it could keep
     * it: a retry needs that message again. Until the agent may have
     * been asked for, any message will do.
     */
    fun lacksPrompt(text: String, images: List<ImageAttachment> = emptyList(), files: List<OutgoingFile> = emptyList()): Boolean =
        agentUnsure && agentKey != null && agentKey.prompt != fingerprint(firstPrompt(text, images, files), images, files)

    /** Whether [text], with [images] and [files], is the first message of the agent that [started]: sent, so no longer a draft. */
    fun sent(text: String, images: List<ImageAttachment> = emptyList(), files: List<OutgoingFile> = emptyList()): Boolean =
        started != null && agentKey?.prompt == fingerprint(firstPrompt(text, images, files), images, files)

    fun encode(): String = MemoryJson.encodeToString(serializer(), this)

    companion object {
        /** What [encode] gave, or null when it can't be read, as from another version of the app. */
        fun decode(text: String): StartMemory? = try {
            MemoryJson.decodeFromString(serializer(), text)
        } catch (_: SerializationException) {
            null
        } catch (_: IllegalArgumentException) {
            null
        }
    }
}

/** What a [WorkStarter] asks of the computer; each fails as [RequestFailed] or [ConnectionLost]. */
interface StartRemote {
    /** Makes a worktree of [project] on the new [branch], and says its name. */
    suspend fun createWorktree(project: String, branch: String): String

    /** Adds [request]'s channel, and says its ID. */
    suspend fun createChannel(request: Call.CreateChannel): String

    /** Starts [request]'s agent, and says which it is. */
    suspend fun startSession(request: Call.StartSession): StartedAgent

    /**
     * Starts [request]'s agent with what goes with its first message. Fails
     * with [ErrorCode.NotFound] when none was started before and the
     * computer doesn't hold its files.
     */
    suspend fun startAttached(request: Call.StartAttached): StartedAgent

    /**
     * Has the computer hold [files] while [then] starts what takes them, by
     * the names it is given. [progress] follows them from 0 to 1, and is null
     * once they are all there: until then nothing has been started, and
     * cancelling leaves nothing on the computer. Where [then] fails and the
     * computer had [lost] them by then, they go once more, and so does it.
     */
    suspend fun <T> staged(
        files: List<OutgoingFile>,
        progress: (Float?) -> Unit,
        lost: (Exception) -> Boolean,
        then: suspend (uploads: List<String>) -> T,
    ): T
}

private val MemoryJson = Json { ignoreUnknownKeys = true }

private fun fingerprint(prompt: String, images: List<ImageAttachment>, files: List<OutgoingFile>): String {
    val words = "${prompt.length}:${prompt.hashCode()}"
    if (images.isEmpty() && files.isEmpty()) return words
    val attached = images.map { "${it.name}:${it.pngBase64.length}:${it.pngBase64.hashCode()}" } + files.map { it.id }
    return "$words:${images.size}:${files.size}:${attached.hashCode()}"
}

private val StartRequest.fingerprint: String get() = fingerprint(prompt, images, files)

/**
 * Carries out one submission of the New chat sheet, however many times
 * the person presses Start: the first message's files, then the worktree,
 * the channel and the agent, each only until it is done. The channel's ID and the agent's idempotency
 * key are minted once by [newId] and kept across the retries, so a request
 * whose answer was lost is repeated as it was and nothing is made twice.
 *
 * What may have been made is fixed: once a start is under way, or failed
 * without knowing whether the computer did it, or made a worktree or the
 * channel, later presses start in the same place, and while the agent may
 * have started, as the same agent; see [StartMemory.placeFixed] and
 * [StartMemory.agentFixed]. A start the computer refused frees what it
 * didn't make, and a change to what the agent starts as then gets a new
 * key, since the computer refuses a key repeated with other parameters.
 * [memory] carries all of it across the app being ended. Not for
 * concurrent use.
 */
class WorkStarter(
    private val remote: StartRemote,
    private val newId: () -> String,
    memory: StartMemory = StartMemory(),
) {
    /**
     * Ended mid-start, an agent that was never asked for is the person's to
     * change again: only one that may have started stays fixed. So is where
     * it starts, unless something may have been made there.
     */
    var memory: StartMemory = freed(memory)
        private set

    /**
     * Told of each change to [memory], before the request it is for, so it
     * can be kept where it outlives the app being ended mid-start.
     */
    var onMemory: suspend (StartMemory) -> Unit = {}

    /** Told how much of the first message's files the computer has, from 0 to 1, and null once it has them. */
    var onFiles: (Float?) -> Unit = {}

    /** The channel this submission has made, once it has. */
    val madeChannel: String? get() = memory.madeChannel

    suspend fun start(request: StartRequest): Started {
        // Done already: nothing more is asked of the computer.
        memory.started?.let { return it }
        val place = memory.place ?: request.place
        val agent = memory.agent ?: request.agent
        // Every ID a request carries is minted and kept before the first is
        // sent, so a start the app was ended in the middle of goes again with them.
        val held = (place as? StartPlace.NewChannel)?.let { new ->
            memory.channel?.takeIf { it.project == new.project && it.checkout == new.checkout }
                ?: StartMemory.HeldChannel(new.project, new.checkout, newId())
        }
        val channel = when (place) {
            is StartPlace.InChannel -> place.channel
            is StartPlace.NewChannel -> held!!.id
        }
        // After a lost answer the same key goes again, whatever changed:
        // the computer then says it can't tell rather than start another.
        val key = memory.agentKey?.takeIf { memory.agentUnsure || (it.channel == channel && it.agent == agent && it.prompt == request.fingerprint) }
            ?: StartMemory.AgentKey(channel, agent, request.fingerprint, newId())
        update(memory.copy(place = place as? StartPlace.NewChannel, agent = agent, channel = held ?: memory.channel, agentKey = key))
        val made = try {
            val agentStarted = withFiles(request.files) { uploads ->
                if (place is StartPlace.NewChannel) channelFor(place)
                step(StartStep.Agent) {
                    if (request.images.isEmpty() && uploads.isEmpty()) {
                        remote.startSession(
                            Call.StartSession(
                                channel, agent.surface, agent.provider, agent.permissionMode, request.prompt, key.key,
                                model = agent.model, reasoning = agent.reasoning, account = agent.account,
                            ),
                        )
                    } else {
                        remote.startAttached(
                            Call.StartAttached(
                                channel, agent.provider, agent.permissionMode, request.prompt, key.key, request.images, uploads,
                                model = agent.model, reasoning = agent.reasoning, account = agent.account,
                            ),
                        )
                    }
                }
            }
            val done = Started(channel, agentStarted.agent, agentStarted.session)
            update(memory.copy(agent = null, placeUnsure = false, agentUnsure = false, started = done))
            done
        } catch (e: StartFailed) {
            if (e.uncertain) {
                // The computer may have done it: ask again for the same.
                update(
                    if (e.step == StartStep.Agent) {
                        memory.copy(placeUnsure = true, agentUnsure = true)
                    } else {
                        memory.copy(placeUnsure = true, agent = memory.agent.takeIf { memory.agentUnsure })
                    },
                )
            } else {
                // Refused, so this attempt made nothing more. What an earlier
                // attempt may have made stays fixed; the rest is the person's
                // to change. A refusal after a lost answer, such as the
                // computer being busy, says nothing about that answer.
                update(freed(memory))
            }
            throw e
        } catch (e: Exception) {
            // Stopped while its files were on their way, or one can't be read any more: it asked for nothing.
            if (!memory.placeUnsure && !memory.agentUnsure) withContext(NonCancellable) { update(freed(memory)) }
            throw e
        }
        return made
    }

    /** [memory] with only what may have been made fixed. */
    private fun freed(memory: StartMemory): StartMemory {
        val madeSomething = memory.madeChannel != null || memory.worktrees.isNotEmpty() || memory.placeUnsure || memory.agentUnsure
        return memory.copy(place = memory.place?.takeIf { madeSomething }, agent = memory.agent.takeIf { memory.agentUnsure })
    }

    /**
     * Starts with [files] held by the computer. They go before anything is
     * made, so stopping them, or a file it refuses, leaves nothing behind.
     * While the agent may have started, it is asked for before they go
     * again: one that did start has them already.
     */
    private suspend fun withFiles(files: List<OutgoingFile>, start: suspend (uploads: List<String>) -> StartedAgent): StartedAgent {
        if (files.isEmpty()) return start(emptyList())
        if (memory.agentUnsure) {
            try {
                return start(files.map { it.id })
            } catch (e: StartFailed) {
                if (!e.lacksFiles) throw e
            }
        }
        return try {
            // Connected anew while the channel was made, the computer may no longer hold them.
            remote.staged(files, onFiles, lost = { it is StartFailed && it.lacksFiles }, start)
        } catch (e: RequestFailed) {
            throw StartFailed(StartStep.Files, e)
        } catch (e: ConnectionLost) {
            throw StartFailed(StartStep.Files, e)
        }
    }

    /** Whether the computer started nothing, as when it doesn't hold the files. */
    private val StartFailed.lacksFiles: Boolean
        get() = step == StartStep.Agent && (cause as? RequestFailed)?.code == ErrorCode.NotFound

    /**
     * Forgets what may have been made and the agent's key, so the next start
     * is a new one, which may make a second channel or agent if the first
     * did start. The worktrees made are kept: they are there, and reused.
     */
    suspend fun startOver() {
        update(StartMemory(worktrees = memory.worktrees))
    }

    /** Records [next], and tells [onMemory] before anything is asked of the computer with it. */
    private suspend fun update(next: StartMemory) {
        memory = next
        onMemory(next)
    }

    /** Makes [place]'s worktree, if new, and its channel, under the ID [start] minted. */
    private suspend fun channelFor(place: StartPlace.NewChannel) {
        val held = checkNotNull(memory.channel)
        val worktree = when (val checkout = place.checkout) {
            Checkout.Main -> null
            is Checkout.Worktree -> checkout.name
            is Checkout.NewWorktree -> {
                memory.worktrees.firstOrNull { it.project == place.project && it.branch == checkout.branch }?.name
                    ?: step(StartStep.Worktree) { remote.createWorktree(place.project, checkout.branch) }.also { name ->
                        update(memory.copy(worktrees = memory.worktrees + StartMemory.MadeWorktree(place.project, checkout.branch, name)))
                    }
            }
        }
        if (!held.made) {
            step(StartStep.Channel) { remote.createChannel(Call.CreateChannel(place.project, held.id, place.title.trim(), worktree)) }
            update(memory.copy(channel = held.copy(made = true)))
        }
    }

    /**
     * Asks the computer for [step]. Until it answers, it may have done it,
     * and the memory says so, should the app be ended meanwhile. Only a
     * refusal puts back what it said before; what is done the caller records.
     */
    private suspend fun <T> step(step: StartStep, block: suspend () -> T): T {
        val before = memory
        update(memory.copy(placeUnsure = true, agentUnsure = memory.agentUnsure || step == StartStep.Agent))
        val failure = try {
            return block()
        } catch (e: RequestFailed) {
            StartFailed(step, e)
        } catch (e: ConnectionLost) {
            StartFailed(step, e)
        }
        if (!failure.uncertain) update(memory.copy(placeUnsure = before.placeUnsure, agentUnsure = before.agentUnsure))
        throw failure
    }
}

/** What a phone whose pairing doesn't allow starting work is told, where it would look to start some. */
fun pairAgainToStartWork(computer: String): String =
    "To start agents from this phone, pair it again on ${computer.ifBlank { "the computer" }}."

/** What a phone whose pairing doesn't allow it is told where it would commit or push. */
fun pairAgainToPublish(computer: String): String =
    "To commit and push from this phone, allow it from the phone menu in cagents on ${computer.ifBlank { "the computer" }}."

/** What a phone that isn't allowed to merge is told, where it would. */
fun allowToMerge(computer: String): String =
    "To merge from this phone, allow it from the phone menu in cagents on ${computer.ifBlank { "the computer" }}."

/**
 * What went wrong with a start, for the person, on [computer]. [withheld]
 * says the computer withholds starting work from this phone, so its refusal
 * is the pairing's, not its policy's.
 */
fun StartFailed.describe(computer: String, withheld: Boolean = false): String {
    if (uncertain) {
        return when (step) {
            StartStep.Files -> error("Nothing is made while files are on their way.")
            StartStep.Worktree -> "The answer about the new worktree was lost. Try again to carry on; nothing is made twice."
            StartStep.Channel -> "The answer about the new channel was lost. Try again to carry on; nothing is made twice."
            // The computer answered that it can't tell, which asking again may not settle.
            StartStep.Agent -> if (cause is RequestFailed) {
                "${computer.ifBlank { "The computer" }} couldn't tell whether the agent started. Try again to find out; if it still can't, look in the channel, or start over for a new one."
            } else {
                "The answer was lost, so the agent may have started. Try again to find out; it won't start a second one."
            }
        }
    }
    if (cause is ConnectionLost) return "Not connected to ${computer.ifBlank { "the computer" }}. Try again once it reconnects."
    val error = (cause as? RequestFailed)?.error
    if (error?.code == ErrorCode.UnknownOp) return unknownOpHint(computer)
    if (error?.code == ErrorCode.NotAllowed && withheld) return pairAgainToStartWork(computer)
    val lead = when (step) {
        StartStep.Files -> "Couldn't send the files."
        StartStep.Worktree -> "Couldn't make the worktree."
        StartStep.Channel -> "Couldn't add the channel."
        StartStep.Agent -> "Couldn't start the agent."
    }
    // The computer writes its messages for the person; a stand-in only when it says nothing.
    val why = error?.message?.trim()?.takeIf { it.isNotEmpty() } ?: when (error?.code) {
        ErrorCode.NotAllowed -> "The computer doesn't allow it."
        ErrorCode.NotFound -> "It's no longer on the computer."
        ErrorCode.Unavailable -> "The computer can't do it just now. Try again in a moment."
        ErrorCode.BadRequest -> "The computer couldn't take what was asked."
        else -> "Something went wrong on the computer."
    }
    return "$lead $why"
}

// ---------------------------------------------------------------------------
// The sheet's choices
// ---------------------------------------------------------------------------

/** The longest first message the computer takes, in UTF-8 bytes. */
const val MAX_PROMPT_BYTES = 256 * 1024

/** The longest one it takes with photos or files, in UTF-8 bytes. */
const val MAX_ATTACHED_PROMPT_BYTES = 64 * 1024

/** The longest word taken into a branch's name; longer ones are rarely words, and may be keys. */
private const val MAX_BRANCH_WORD = 12

/** How many words it takes: with the longest, still within the 80 characters of a worktree's folder. */
private const val MAX_BRANCH_WORDS = 5

/**
 * The branch of a new worktree for the chat [message] starts: its first
 * plain words, to know it by on the computer, and [id], which tells it from
 * any other's. Anything with digits in it stays out, as a key or token would
 * otherwise end up in a name that is pushed.
 */
fun worktreeBranch(message: String, id: String): String {
    val words = message.lowercase().replace("'", "").replace("\u2019", "").split(Regex("[^\\p{L}\\p{N}_]+"))
        .filter { word -> word.length <= MAX_BRANCH_WORD && word.isNotEmpty() && word.all { it in 'a'..'z' } }
        .take(MAX_BRANCH_WORDS)
    return (words.ifEmpty { listOf("chat") } + id).joinToString("-")
}

/**
 * Why [branch] can't name a new worktree's branch, in the computer's words,
 * or null when it can. Its folder is the branch with each `/` as `-`: at
 * most 80 letters, digits, dots, hyphens and underscores, not starting with
 * a hyphen. A blank branch has no problem to show, though it can't start.
 */
fun branchProblem(branch: String): String? {
    if (branch.isEmpty()) return null
    if (branch != branch.trim()) return "A branch name can't start or end with a space."
    val folder = branch.replace('/', '-')
    val fits = folder.length <= 80 && folder != "." && folder != ".." && !folder.startsWith('-') &&
        folder.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it == '-' || it == '_' || it == '.' }
    return if (fits) null else "A branch name can have at most 80 letters, digits, dots, hyphens, underscores or slashes, and can't start with a hyphen."
}

/** Why [prompt] can't be sent as a first message, or, [attached], with photos or files; null when it can or is still empty. */
fun promptProblem(prompt: String, attached: Boolean = false): String? {
    val bytes = prompt.encodeToByteArray().size
    return when {
        bytes > MAX_PROMPT_BYTES || escapedBytes(prompt) > MAX_ESCAPED_PROMPT_BYTES -> "The first message is too long to send from the phone."
        attached && bytes > MAX_ATTACHED_PROMPT_BYTES -> "The first message is too long to send with photos or files."
        else -> null
    }
}

/**
 * The most the first message may take once escaped for the request's line,
 * which the computer reads up to 1 MiB of: control characters take six
 * bytes each there, so a message within [MAX_PROMPT_BYTES] could overflow it.
 */
private const val MAX_ESCAPED_PROMPT_BYTES = 768 * 1024

/** [prompt]'s size in a JSON string, in UTF-8 bytes. */
private fun escapedBytes(prompt: String): Int = prompt.encodeToByteArray().size +
    prompt.sumOf { c ->
        when (c) {
            '"', '\\', '\n', '\r', '\t', '\b', '\u000C' -> 1
            else -> if (c < ' ') 5 else 0
        }
    }

/** The checkout the person chose for a new channel. */
sealed interface CheckoutChoice {
    data object Main : CheckoutChoice
    data class Worktree(val name: String) : CheckoutChoice
    data object New : CheckoutChoice
}

/** The model and reasoning effort the person chose, each null for the provider's own default. */
@Serializable
data class ModelPick(val model: String?, val reasoning: String?)

/** The permission mode the person chose, null for the one the provider's own settings choose. */
data class ModePick(val mode: String?)

/**
 * What the phone last started on a computer in place of what the computer
 * would have, which the next chat there starts as: the provider, and with
 * each provider its model and effort. Each holds for as long as the
 * computer would still start the same thing, so a default made there since
 * comes first. Permissions are never kept: the computer says which it used
 * last, and leaves out those that let an agent act without asking.
 */
@Serializable
data class LastStart(val provider: Used<String>? = null, val models: Map<String, Used<ModelPick>> = emptyMap()) {
    /** [choice], used where the computer would have started [instead]. */
    @Serializable
    data class Used<T>(val choice: T, val instead: T?)

    /** After [agent] started too, where the computer offered [options]. */
    fun then(agent: AgentChoice, options: WorkOptions): LastStart {
        val own = options.providers.firstOrNull { it.id == agent.provider }?.usual?.pick
        val model = ModelPick(agent.model, agent.reasoning)
        return LastStart(
            Used(agent.provider, options.defaultProvider).takeIf { it.choice != it.instead },
            if (own == null || model == own) models - agent.provider else models + (agent.provider to Used(model, own)),
        )
    }

    /** The provider used last, unless [options] would start another one than then. */
    internal fun provider(options: WorkOptions): String? = provider?.takeIf { it.instead == options.defaultProvider }?.choice

    /** The model [provider] was used with last, unless the computer would start it on another one than then. */
    internal fun model(provider: StartProvider?): ModelPick? =
        models[provider?.id]?.takeIf { it.instead == provider?.usual?.pick }?.choice

    fun encode(): String = MemoryJson.encodeToString(serializer(), this)

    companion object {
        /** What [encode] gave; nothing when it can't be read, as from another version of the app. */
        fun decode(text: String): LastStart = try {
            MemoryJson.decodeFromString(serializer(), text)
        } catch (_: IllegalArgumentException) {
            LastStart()
        }
    }
}

/**
 * What the person chose in the sheet, each null until they choose: what
 * they used last and the computer's defaults fill in the rest once its
 * options arrive.
 */
data class StartChoices(
    /** Chosen with its model. */
    val provider: String? = null,
    val permissionMode: ModePick? = null,
    val checkout: CheckoutChoice = CheckoutChoice.Main,
    /** By its ID; null leaves it to the computer, which may pick one as the agent starts. */
    val account: String? = null,
    val model: ModelPick? = null,
) {
    /**
     * Chooses [provider], on the model it would start with. An account, mode
     * and model are one provider's own, so another starts from its own;
     * the one [shown] already keeps what was chosen of it.
     */
    fun withProvider(provider: StartProvider, shown: ResolvedStart): StartChoices =
        if (provider.id == shown.provider?.id) {
            copy(provider = provider.id)
        } else {
            copy(provider = provider.id, permissionMode = null, account = null, model = null)
        }

    /**
     * Chooses the model of [row], keeping the reasoning effort [shown] where
     * that model offers it, as switching a conversation's model does. What
     * was chosen before and is gone since is let go of.
     */
    fun withModel(row: ModelRow, shown: ResolvedStart): StartChoices = copy(
        provider = provider?.let { shown.provider?.id },
        permissionMode = permissionMode?.takeIf { it.mode == null || it.mode == shown.permissionMode?.id },
        account = account?.takeIf { it == shown.account?.id },
        model = ModelPick(row.id, shown.reasoning?.takeIf { it in row.reasoning }),
    )

    /**
     * Chooses the reasoning effort [level] of the model [shown], or with null
     * that model's own. A model Claude's settings name is left unnamed: its
     * list calls `opus[1m]` just `opus`, which would lose its context size.
     * That holds too where its row is the default's, both being one model.
     */
    fun withReasoning(level: String?, shown: ResolvedStart): StartChoices =
        copy(model = ModelPick(shown.model ?: DEFAULT_ALIAS.takeIf { it == shown.modelRow.id && it == shown.offer.defaultModel }, level))

    /**
     * What starts: these choices, else what was used [last] where [options]
     * still offers it, else the computer's defaults.
     */
    fun resolve(options: WorkOptions, last: LastStart = LastStart()): ResolvedStart {
        val providers = options.providers.filter { Surface.Chat in it.surfaces }
        val named = providers.firstOrNull { it.id == provider } ?: last.provider(options)?.let { used -> providers.firstOrNull { it.id == used } }
        val agent = named ?: providers.firstOrNull { it.id == options.defaultProvider } ?: providers.firstOrNull()
        val used = last.model(agent)
        val accounts = agent?.accounts.orEmpty()
        val account = accounts.firstOrNull { it.id == account } ?: accounts.firstOrNull { it.id == agent?.defaultAccount }
        val offer = account?.offer ?: agent?.offer ?: StartOffer()
        val modes = offer.permissionModes
        val picked = permissionMode?.takeIf { pick -> pick.mode == null || modes.any { it.id == pick.mode } }
        val modeId = if (picked != null) picked.mode else offer.defaultPermissionMode
        val mode = modes.firstOrNull { it.id == modeId }
        // The provider's default by its name in a list, chosen where there is none.
        val model = model?.let { if (it.model == DEFAULT_ALIAS && offer.models.none { listed -> listed.id == DEFAULT_ALIAS }) it.copy(model = null) else it }
        // Another account may not have the model chosen, or not at that
        // effort. The one the computer remembers is there to choose even
        // while its list isn't known.
        val chosenModel = model?.takeIf { pick -> pick.model == null || pick.model == offer.model || offer.models.any { it.id == pick.model } }
            // Without a list, only the computer knows whether it still has the one used last.
            ?: used?.takeIf { it.model == null && offer.models.isNotEmpty() || offer.models.any { model -> model.id == it.model } }
        val pick = chosenModel?.let { pick -> pick.copy(reasoning = pick.reasoning?.takeIf { it in offer.modelRow(pick.model).reasoning }) }
            ?: offer.pick
        // Each says why a default isn't what was chosen for new chats, until the person chooses here,
        // or that what they chose here is gone, as once the computer has read its models again.
        val agentGone = provider != null && agent != null && agent.id != provider
        val gone = listOfNotNull(
            "model".takeIf { model != null && chosenModel?.model != model.model && (chosenModel != null || offer.modelReplaced == null) },
            "permissions".takeIf { permissionMode != null && picked == null && offer.permissionModeReplaced == null },
            "account".takeIf { this.account != null && account?.id != this.account },
        )
        val replaced = listOfNotNull(
            options.defaultProviderReplaced.takeIf { agent != named && agent?.id == options.defaultProvider },
            offer.modelReplaced.takeIf { chosenModel == null },
            offer.permissionModeReplaced.takeIf { picked == null },
        ) + (if (agentGone) listOf("agent") else gone).map { "The $it you chose ${if (it == "permissions") "aren't" else "isn't"} offered here now." }
        val checkout = when (checkout) {
            CheckoutChoice.Main -> CheckoutChoice.Main
            is CheckoutChoice.Worktree -> checkout.takeIf { it.name in options.worktrees } ?: CheckoutChoice.Main
            CheckoutChoice.New -> checkout.takeIf { options.canCreateWorktrees } ?: CheckoutChoice.Main
        }
        val preferred = if (account == null) accounts.firstOrNull { it.id == agent?.preferredAccount } else null
        return ResolvedStart(
            providers, agent, mode, checkout, account, offer, pick.model, pick.reasoning, preferred,
            replaced, mustChoosePermissions = offer.mustChoosePermissionMode && mode == null,
        )
    }

    /** The one list of models: each provider with its own, since choosing a model decides who runs it. */
    fun modelGroups(options: WorkOptions, last: LastStart = LastStart()): List<ModelGroup> {
        val now = resolve(options, last)
        return now.providers.map { provider ->
            val choices = withProvider(provider, now)
            ModelGroup(provider, choices, choices.resolve(options, last), selected = provider.id == now.provider?.id)
        }
    }
}

/** The models of one [provider] to start on. */
class ModelGroup(
    val provider: StartProvider,
    /** What choosing the provider alone asks for, as where the computer can't list its models. */
    val choices: StartChoices,
    /** What would start then. */
    val shown: ResolvedStart,
    /** Whether it is the one that starts now. */
    val selected: Boolean,
) {
    val rows: List<ModelRow> get() = shown.offer.modelRows(shown.model)

    /** What starts now, if it is one of these. */
    val selectedRow: ModelRow? get() = shown.modelRow.takeIf { selected }

    fun choose(row: ModelRow): StartChoices = choices.withModel(row, shown)
}

/**
 * What starts otherwise than [options] would have it, of what the sheet
 * doesn't show by itself: its permissions, account and worktree.
 */
fun ResolvedStart.changes(options: WorkOptions): List<String> {
    val usual = StartChoices(provider = provider?.id).resolve(options)
    return listOfNotNull(
        permissionMode?.label?.takeIf { permissionMode.id != usual.permissionMode?.id },
        account?.label?.takeIf { account.id != usual.account?.id },
        when (checkout) {
            CheckoutChoice.Main -> null
            CheckoutChoice.New -> "New worktree"
            is CheckoutChoice.Worktree -> checkout.name
        },
    )
}

/** What starts, once the computer's options fill in what the person left. */
data class ResolvedStart(
    /** The providers that can start a chat here. */
    val providers: List<StartProvider>,
    val provider: StartProvider?,
    /** Null when the provider takes none, or leaves it to its own default. */
    val permissionMode: PermissionMode?,
    val checkout: CheckoutChoice,
    /** Null when there is no choice of one, or the computer picks it as the agent starts. */
    val account: StartAccount? = null,
    /** What [provider] offers on [account]. */
    val offer: StartOffer = StartOffer(),
    /** Null for the provider's own default, as is [reasoning]. */
    val model: String? = null,
    val reasoning: String? = null,
    /** While [account] is left to the computer, the one it picks for as long as that can take work. */
    val preferredAccount: StartAccount? = null,
    /** What starts in place of what was chosen for new chats, in the computer's words. */
    val replaced: List<String> = emptyList(),
    /** The person has to choose [permissionMode] before anything starts: every one offered allows more than they chose for new chats. */
    val mustChoosePermissions: Boolean = false,
    /** A chat, unless a start kept by an earlier version of the app asked for a terminal agent. */
    val kind: Surface = Surface.Chat,
) {
    /** The row of [StartOffer.modelRows] that starts. */
    val modelRow: ModelRow get() = offer.modelRow(model)

    /**
     * The request Start sends for a new channel in [project] (when [channel]
     * is null) or a new agent in [channel], with [text], [images] and [files]
     * as its first message; null while something it needs is missing or
     * doesn't fit. Only a chat takes photos and files.
     */
    fun request(
        project: String,
        channel: String?,
        title: String,
        branch: String,
        text: String,
        images: List<ImageAttachment> = emptyList(),
        files: List<OutgoingFile> = emptyList(),
    ): StartRequest? {
        val provider = provider ?: return null
        if (mustChoosePermissions) return null
        val attached = images.isNotEmpty() || files.isNotEmpty()
        if (attached && kind != Surface.Chat) return null
        val prompt = firstPrompt(text, images, files)
        if (prompt.isBlank() || promptProblem(prompt, attached) != null) return null
        val place = if (channel != null) {
            StartPlace.InChannel(channel)
        } else {
            val checkout = when (checkout) {
                CheckoutChoice.Main -> Checkout.Main
                is CheckoutChoice.Worktree -> Checkout.Worktree(checkout.name)
                CheckoutChoice.New -> {
                    if (branch.isEmpty() || branchProblem(branch) != null) return null
                    Checkout.NewWorktree(branch)
                }
            }
            StartPlace.NewChannel(project, title.trim(), checkout)
        }
        return StartRequest(place, kind, provider.id, permissionMode?.id, prompt, model, reasoning, account?.id, images, files)
    }
}

/**
 * What the sheet shows while [agent] may have started and is asked for
 * again as it was: that agent, whatever the computer offers now, so the
 * person sees what a retry sends.
 */
fun ResolvedStart.fixedTo(agent: AgentChoice): ResolvedStart {
    val listed = providers.firstOrNull { it.id == agent.provider }
    val provider = listed ?: StartProvider(agent.provider, surfaces = listOf(agent.surface))
    val account = agent.account?.let { id -> provider.accounts.firstOrNull { it.id == id } ?: StartAccount(id, "An account no longer listed") }
    val offer = account?.offer ?: provider.offer
    val mode = agent.permissionMode?.let { id -> offer.permissionModes.firstOrNull { it.id == id } ?: PermissionMode(id, "Permissions no longer offered") }
    return copy(
        providers = providers + listOfNotNull(provider.takeIf { listed == null }),
        kind = agent.surface,
        provider = provider,
        permissionMode = mode,
        account = account,
        // A mode no longer offered is shown all the same, as the one sent.
        offer = offer.copy(permissionModes = (offer.permissionModes + listOfNotNull(mode)).distinct()),
        model = agent.model,
        reasoning = agent.reasoning,
        // It may have started on another since.
        preferredAccount = null,
        replaced = emptyList(),
        mustChoosePermissions = false,
    )
}

// ---------------------------------------------------------------------------
// Models and accounts, as the desktop's pickers name them
// ---------------------------------------------------------------------------

/** What a provider's default is called while it hasn't said which model that is. */
const val UNNAMED_DEFAULT = "Default model"

/** Claude lists its default as a model of its own, under this ID. */
private const val DEFAULT_ALIAS = "default"

/** What the computer would start on when nothing is chosen. */
private val StartOffer.pick: ModelPick get() = ModelPick(model, reasoning)

/** What [this] starts with when no account is chosen. */
private val StartProvider.usual: StartOffer get() = accounts.firstOrNull { it.id == defaultAccount }?.offer ?: offer

/** One row of the model list: a model by its [id], or with none the provider's own default. */
data class ModelRow(
    val id: String?,
    val label: String,
    /** The provider's default, whether or not it lists that as a model of its own. */
    val isDefault: Boolean = false,
    /** The efforts it offers, lowest first. */
    val reasoning: List<String> = emptyList(),
    /** The effort it runs at unless another is chosen, where the provider says. */
    val defaultReasoning: String? = null,
)

/**
 * The models of [this] to show a person choosing among them.
 *
 * A dated entry that [ModelChoice.repeats] an alias in the same list is hidden
 * unless it is among [inUse]; when it is, the alias it repeats is hidden in its
 * place so the model still appears once.
 */
fun List<ModelChoice>.withoutRepeats(vararg inUse: String?): List<ModelChoice> {
    val ids = mapTo(HashSet()) { it.id }
    val used = inUse.filterNotNullTo(HashSet())
    val replaced = mapNotNullTo(HashSet()) { model -> model.repeats?.takeIf { model.id in used && it in ids } }
    return filter { model ->
        val repeats = model.repeats?.takeIf { it in ids }
        model.id in used || (repeats == null && model.id !in replaced)
    }
}

/**
 * The model list: the provider's default first, saying what it is where the
 * provider has, then its other models. The model the default already names
 * isn't listed twice, unless it is the one [chosen]. One chosen that the
 * list doesn't have, as while it is unknown, is listed by its ID. The
 * effort the computer remembers is one its model has, listed or not.
 *
 * Claude's settings can start it on another model than the default it lists,
 * which stays a choice of its own. Where they name one the list doesn't have,
 * [StartOffer.defaultModel] is absent and a row of its own stands for it.
 */
fun StartOffer.modelRows(chosen: String?): List<ModelRow> {
    val alias = models.firstOrNull { it.id == DEFAULT_ALIAS }
    val default = alias ?: models.firstOrNull { it.id == defaultModel }
    val label = when {
        default == null -> UNNAMED_DEFAULT
        default.label.startsWith("default", ignoreCase = true) -> default.label
        else -> "Default (${default.label})"
    }
    fun row(model: ModelChoice) = ModelRow(model.id, model.label, reasoning = model.reasoning, defaultReasoning = model.defaultReasoning)
    return buildList {
        add(ModelRow(alias?.id, label, isDefault = true, default?.reasoning.orEmpty(), default?.defaultReasoning))
        if (alias != null && defaultModel == null) {
            add(ModelRow(null, "Set in Claude's settings", reasoning = alias.reasoning, defaultReasoning = alias.defaultReasoning))
        }
        models.withoutRepeats(chosen)
            .filter { it != alias && (it.id == chosen || (it.id != default?.repeats && "Default (${it.label})" != label)) }
            .mapTo(this, ::row)
        if (chosen != null && none { it.id == chosen }) add(ModelRow(chosen, chosen))
    }.distinctBy { it.id }.map { row ->
        val remembered = reasoning?.takeIf { it !in row.reasoning && if (model == null) row.isDefault else row.id == model }
        if (remembered == null) row else row.copy(reasoning = row.reasoning + remembered)
    }
}

/** The row of [StartOffer.modelRows] for the model [id], or for null that of the one that runs when a start names none. */
fun StartOffer.modelRow(id: String?): ModelRow = modelRows(id).let { rows ->
    rows.firstOrNull { it.id == id } ?: rows.firstOrNull { it.id == defaultModel } ?: rows.first()
}

/** Whether [this] is a default its provider hasn't named, which says nothing without the provider beside it. */
val ModelRow.unnamed: Boolean get() = isDefault && label == UNNAMED_DEFAULT

/** What starts, as the button that changes it says: the model, and the effort where that isn't the model's own. */
val ResolvedStart.modelLabel: String
    get() = modelLabel(modelRow.label, reasoning, modelRow.defaultReasoning)

/** The one of these a chat on [model] runs on: the provider's default where it names none. */
fun Catalog.current(model: String?): ModelChoice? = models.firstOrNull { it.id == (model ?: DEFAULT_ALIAS) }

/** What a list calls "Default (Opus 5.6)", by the model it stands for; "Default (recommended)" doesn't say which. */
private val DEFAULT_OF = Regex("""Default \((.+)\)""", RegexOption.IGNORE_CASE)
private fun modelName(name: String): String = when (val of = DEFAULT_OF.matchEntire(name)?.groupValues?.get(1)) {
    null -> name
    else -> if (of.equals("recommended", ignoreCase = true)) UNNAMED_DEFAULT else of
}

/** A model's button: its [name], a default's being the model it stands for, and [effort] unless that is its [usual] one. */
fun modelLabel(name: String, effort: String?, usual: String?, fast: Boolean = false): String =
    listOfNotNull(modelName(name), effort?.takeIf { it.isNotBlank() && it != usual }?.let(::reasoningLabel), "Fast".takeIf { fast }).joinToString(" · ")

/**
 * A saved conversation's model as people call it, such as "Sonnet 4.5" or
 * "GPT-5.4"; null when unknown or when it is only a placeholder such as
 * "Default model" or "Set in Claude's settings".
 */
fun savedModelLabel(raw: String?): String? {
    val trimmed = raw?.trim()?.takeIf { it.isNotEmpty() } ?: return null
    val unwrapped = DEFAULT_OF.matchEntire(trimmed)?.groupValues?.get(1)?.trim() ?: trimmed
    if (
        unwrapped.isEmpty() ||
        unwrapped.equals(DEFAULT_ALIAS, ignoreCase = true) ||
        unwrapped.equals("recommended", ignoreCase = true) ||
        unwrapped.equals(UNNAMED_DEFAULT, ignoreCase = true) ||
        unwrapped.equals("Set in Claude's settings", ignoreCase = true)
    ) {
        return null
    }
    val plain = MODEL_DATE_SUFFIX.replace(unwrapped, "")
    return when {
        plain.startsWith("claude-", ignoreCase = true) ->
            formatModelParts(plain.substring("claude-".length)).ifEmpty { unwrapped }
        plain.startsWith("gpt-", ignoreCase = true) ->
            formatModelParts(plain.substring("gpt-".length)).let { if (it.isEmpty()) unwrapped else "GPT-$it" }
        plain.startsWith("gemini-", ignoreCase = true) ->
            formatModelParts(plain.substring("gemini-".length)).let { if (it.isEmpty()) unwrapped else "Gemini $it" }
        else -> unwrapped
    }
}

private val MODEL_DATE_SUFFIX = Regex("""-\d{8}$""")

private fun formatModelParts(rest: String): String = buildString {
    var afterNumber = false
    rest.split('-').filter { it.isNotEmpty() }.forEachIndexed { index, part ->
        val number = part.all(Char::isDigit)
        if (index > 0) append(if (number && afterNumber) '.' else ' ')
        append(part[0].uppercaseChar())
        append(part.substring(1))
        afterNumber = number
    }
}

/** What [this] row's own effort is called: "Default (High)" where the provider says what it is. */
val ModelRow.defaultReasoningLabel: String
    get() = defaultReasoning?.let { "Default (${reasoningLabel(it)})" } ?: "Default"

/** What choosing [this] account means now, such as "Max 20x · Weekly: 57% left"; null when nothing is known of it. */
fun StartAccount.standing(now: Long): String? = listOfNotNull(
    plan,
    when {
        signedOut -> "Signed out"
        allowance != null -> "${allowance.label}: ${allowance.leftPercent}% left"
        limited -> "Limited"
        usageState == AccountUsageState.Unread -> "Usage not read yet"
        usageState == AccountUsageState.Unavailable -> "Usage unavailable"
        usageState == AccountUsageState.Unreported -> "Usage not reported"
        else -> null
    },
    allowance?.resetsAt?.takeIf { it > now && (limited || allowance.leftPercent == 0) }?.let { "resets in ${shortSpan(it - now)}" },
).joinToString(" · ").ifEmpty { null }

/** Whether [this] can take no work for now, so the computer picks another where it may. */
private val StartAccount.out: Boolean get() = signedOut || limited

/**
 * What leaving the account to the computer is called, as on the computer: "Auto", with the account the person chose
 * for new work while that takes it, as in "Auto (Personal)".
 */
val ResolvedStart.automaticAccountLabel: String
    get() = preferredAccount?.takeIf { !it.out }?.let { "Auto (${it.label})" } ?: "Auto"

/** What leaving the account to the computer means now. */
val ResolvedStart.automaticAccountDetail: String
    get() = automaticAccountProblem ?: when {
        provider?.id !in MovesAccounts -> "Stays on the account it starts on"
        preferredAccount == null -> "Can switch accounts between turns"
        else -> "Moves to another account if ${preferredAccount.label} runs out"
    }

/** Why the computer won't start on the account it prefers, and what it does instead; null while it will. */
val ResolvedStart.automaticAccountProblem: String?
    get() = preferredAccount?.takeIf { it.out }?.let { preferred ->
        val why = "${preferred.label} ${if (preferred.signedOut) "is signed out" else "has run out"}"
        // The computer leaves it only for one it has read to have usage left.
        val another = provider?.accounts.orEmpty().any { !it.out && it.allowance != null }
        if (another) "$why, so another account starts it" else "$why, and no other account is known to have usage left"
    }

/** The providers whose conversations the computer can move to another account. */
private val MovesAccounts = setOf("claude", "codex")

/** How long until something, to the unit that matters: "4 min", "3 h", "2 d". */
private fun shortSpan(ms: Long): String {
    val minutes = (ms + 59_999) / 60_000
    return when {
        minutes < 60 -> "$minutes min"
        minutes < 48 * 60 -> "${(minutes + 30) / 60} h"
        else -> "${(minutes + 12 * 60) / (24 * 60)} d"
    }
}

/** What the sheet shows while the new channel may have been made at [place] and is asked for again as it was. */
fun ResolvedStart.fixedTo(place: StartPlace.NewChannel): ResolvedStart = copy(checkout = place.checkout.choice)

/** The choice in the sheet that asks for [this] checkout. */
val Checkout.choice: CheckoutChoice
    get() = when (this) {
        Checkout.Main -> CheckoutChoice.Main
        is Checkout.Worktree -> CheckoutChoice.Worktree(name)
        is Checkout.NewWorktree -> CheckoutChoice.New
    }
