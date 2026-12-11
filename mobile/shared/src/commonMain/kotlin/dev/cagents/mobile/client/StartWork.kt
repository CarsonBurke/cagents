package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.PermissionMode
import dev.cagents.mobile.protocol.StartProvider
import dev.cagents.mobile.protocol.Surface
import dev.cagents.mobile.protocol.WorkOptions
import kotlinx.coroutines.CancellationException
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json

// Starting work from the phone, as the desktop's New channel and New tab do:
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
 * One press of Start: where, as what, on which provider, in which mode and
 * on which model and reasoning, with what first message. Each of
 * [permissionMode], [model] and [reasoning] is what the sheet showed; absent
 * is the provider's own default, never what the computer remembers.
 */
data class StartRequest(
    val place: StartPlace,
    val surface: Surface,
    val provider: String,
    val permissionMode: String?,
    val prompt: String,
    val model: String? = null,
    val reasoning: String? = null,
)

/** What a start made: the channel the agent is in, and the agent. */
@Serializable
data class Started(val channel: String, val agent: String, val session: String?)

/** The request a start was making when it failed. */
enum class StartStep { Worktree, Channel, Agent }

/** A start failed at [step]; [cause] is the [RequestFailed] or [ConnectionLost] that ended it. */
class StartFailed(val step: StartStep, override val cause: Exception) : Exception(cause.message, cause) {
    /**
     * Whether the computer may have done it: its answer was lost. Starting
     * again with the same [WorkStarter] finds out without doing it twice.
     */
    val uncertain: Boolean
        get() = (cause is ConnectionLost && !cause.unsent) || (cause as? RequestFailed)?.code == ErrorCode.OutcomeUnknown
}

/** What a start's agent is, apart from its first message. */
@Serializable
data class AgentChoice(
    val surface: Surface,
    val provider: String,
    val permissionMode: String? = null,
    val model: String? = null,
    val reasoning: String? = null,
)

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
     * [prompt] fingerprints: its length and hash, which keeps a long message
     * out of what is saved.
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
     * Whether [prompt] isn't the first message the agent that may have
     * started was asked for, as when the app was ended and couldn't keep a
     * long one: a retry needs that message again. Until the agent may have
     * been asked for, any message will do.
     */
    fun lacksPrompt(prompt: String): Boolean = agentUnsure && agentKey != null && agentKey.prompt != fingerprint(prompt)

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

private val MemoryJson = Json { ignoreUnknownKeys = true }

private fun fingerprint(prompt: String): String = "${prompt.length}:${prompt.hashCode()}"

/**
 * Carries out one submission of the New channel sheet, however many times
 * the person presses Start: the worktree, then the channel, then the agent,
 * each only until it is done. The channel's ID and the agent's idempotency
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
    private val remote: RemoteController,
    private val newId: () -> String,
    memory: StartMemory = StartMemory(),
) {
    /**
     * Ended mid-start, an agent that was never asked for is the person's to
     * change again: only one that may have started stays fixed.
     */
    var memory: StartMemory = memory.copy(agent = memory.agent.takeIf { memory.agentUnsure })
        private set

    /**
     * Told of each change to [memory], before the request it is for, so it
     * can be kept where it outlives the app being ended mid-start.
     */
    var onMemory: suspend (StartMemory) -> Unit = {}

    /** The channel this submission has made, once it has. */
    val madeChannel: String? get() = memory.madeChannel

    suspend fun start(request: StartRequest): Started {
        // Done already: nothing more is asked of the computer.
        memory.started?.let { return it }
        val place = memory.place ?: request.place
        val agent = memory.agent ?: AgentChoice(request.surface, request.provider, request.permissionMode, request.model, request.reasoning)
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
        val key = memory.agentKey?.takeIf { memory.agentUnsure || (it.channel == channel && it.agent == agent && it.prompt == fingerprint(request.prompt)) }
            ?: StartMemory.AgentKey(channel, agent, fingerprint(request.prompt), newId())
        update(memory.copy(place = place as? StartPlace.NewChannel, agent = agent, channel = held ?: memory.channel, agentKey = key))
        val made = try {
            if (place is StartPlace.NewChannel) channelFor(place)
            val call = Call.StartSession(
                channel, agent.surface, agent.provider, agent.permissionMode, request.prompt, key.key,
                model = agent.model, reasoning = agent.reasoning,
            )
            val agentStarted = step(StartStep.Agent) { remote.startSession(call) }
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
                val madeSomething = memory.madeChannel != null || memory.worktrees.isNotEmpty() || memory.placeUnsure
                update(memory.copy(place = memory.place?.takeIf { madeSomething }, agent = memory.agent.takeIf { memory.agentUnsure }))
            }
            throw e
        }
        return made
    }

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

/**
 * What went wrong with a start, for the person, on [computer]. [withheld]
 * says the computer withholds starting work from this phone, so its refusal
 * is the pairing's, not its policy's.
 */
fun StartFailed.describe(computer: String, withheld: Boolean = false): String {
    if (uncertain) {
        return when (step) {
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

/** The longest channel name the computer takes, in characters. */
const val MAX_CHANNEL_TITLE = 200

/** The longest first message the computer takes, in UTF-8 bytes. */
const val MAX_PROMPT_BYTES = 256 * 1024

/** The kinds of agent the sheet offers, in its order. */
val StartKinds = listOf(Surface.Chat, Surface.Terminal)

/**
 * What the person typed as a channel's name, as the computer takes it: one
 * line, at most [MAX_CHANNEL_TITLE] characters, without what the computer
 * refuses because it shows nothing or reorders the text around it, which
 * could make a name read otherwise than it is: bidirectional marks and
 * overrides, format characters other than the joiners emoji need, Hangul
 * fillers and tag characters.
 */
fun channelTitleInput(text: String): String {
    val kept = StringBuilder()
    var i = 0
    while (i < text.length) {
        val c = text[i]
        if (c.isHighSurrogate() && i + 1 < text.length && text[i + 1].isLowSurrogate()) {
            val point = 0x10000 + ((c.code - 0xD800) shl 10) + (text[i + 1].code - 0xDC00)
            if (!isSupplementaryFormat(point)) kept.append(c).append(text[i + 1])
            i += 2
            continue
        }
        when {
            isBidiControl(c) || c in HangulFillers -> {}
            c.category == CharCategory.FORMAT && c != '\u200C' && c != '\u200D' -> {}
            c.isISOControl() || c.category == CharCategory.LINE_SEPARATOR || c.category == CharCategory.PARAGRAPH_SEPARATOR -> kept.append(' ')
            else -> kept.append(c)
        }
        i++
    }
    return kept.toString().take(MAX_CHANNEL_TITLE).let { if (it.lastOrNull()?.isHighSurrogate() == true) it.dropLast(1) else it }
}

/**
 * The format characters beyond the Basic Multilingual Plane, as of Unicode
 * 16, which a [Char] can't tell: Kaithi and Egyptian format controls,
 * shorthand format controls, musical symbol formatting and the tags.
 */
private fun isSupplementaryFormat(point: Int): Boolean =
    point == 0x110BD || point == 0x110CD || point in 0x13430..0x1343F || point in 0x1BCA0..0x1BCA3 ||
        point in 0x1D173..0x1D17A || point == 0xE0001 || point in 0xE0020..0xE007F

/** Letters that show as blank space, which the computer refuses in names. */
private const val HangulFillers = "\u115F\u1160\u3164\uFFA0"

/** U+061C, U+200E, U+200F, U+202A to U+202E and U+2066 to U+2069, which the computer refuses in names. */
private fun isBidiControl(c: Char): Boolean =
    c == '\u061C' || c == '\u200E' || c == '\u200F' || c in '\u202A'..'\u202E' || c in '\u2066'..'\u2069'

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

/** Why [prompt] can't be sent as a first message, or null when it can or is still empty. */
fun promptProblem(prompt: String): String? =
    if (prompt.encodeToByteArray().size > MAX_PROMPT_BYTES || escapedBytes(prompt) > MAX_ESCAPED_PROMPT_BYTES) {
        "The first message is too long to send from the phone."
    } else {
        null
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

/**
 * What the person chose in the sheet, each null until they choose: the
 * computer's defaults fill in the rest once its options arrive.
 */
data class StartChoices(
    val kind: Surface? = null,
    val provider: String? = null,
    val permissionMode: String? = null,
    val checkout: CheckoutChoice = CheckoutChoice.Main,
) {
    /** Chooses [kind]; a provider chosen that can't start as it gives way to the default. */
    fun withKind(kind: Surface, options: WorkOptions): StartChoices {
        val chosen = options.providers.firstOrNull { it.id == provider }
        return copy(kind = kind, provider = provider.takeIf { chosen == null || kind in chosen.surfaces })
    }

    /** Chooses [provider]; the kind follows it when it can't start as the kind chosen. */
    fun withProvider(provider: StartProvider, options: WorkOptions): StartChoices {
        val kind = resolve(options).kind
        return copy(provider = provider.id, kind = if (kind != null && kind in provider.surfaces) kind else provider.kinds.firstOrNull())
    }

    /** What starts, by these choices and [options]'s defaults. */
    fun resolve(options: WorkOptions): ResolvedStart {
        val providers = options.providers.filter { it.kinds.isNotEmpty() }
        val kinds = StartKinds.filter { kind -> providers.any { kind in it.surfaces } }
        val chosen = providers.firstOrNull { it.id == provider }
        val kind = kind?.takeIf { it in kinds } ?: chosen?.kinds?.firstOrNull() ?: kinds.firstOrNull()
        val starts = providers.filter { kind != null && kind in it.surfaces }
        val agent = chosen?.takeIf { it in starts }
            ?: starts.firstOrNull { it.id == options.defaultProvider }
            ?: starts.firstOrNull()
        val modes = agent?.permissionModes.orEmpty()
        val mode = modes.firstOrNull { it.id == permissionMode } ?: modes.firstOrNull { it.id == agent?.defaultPermissionMode }
        val checkout = when (checkout) {
            CheckoutChoice.Main -> CheckoutChoice.Main
            is CheckoutChoice.Worktree -> checkout.takeIf { it.name in options.worktrees } ?: CheckoutChoice.Main
            CheckoutChoice.New -> checkout.takeIf { options.canCreateWorktrees } ?: CheckoutChoice.Main
        }
        return ResolvedStart(providers, kinds, kind, agent, mode, checkout)
    }
}

/** What starts, once the computer's options fill in what the person left. */
data class ResolvedStart(
    /** The providers that can start something here. */
    val providers: List<StartProvider>,
    /** The kinds any of them can start as. */
    val kinds: List<Surface>,
    val kind: Surface?,
    val provider: StartProvider?,
    /** Null when the provider takes none, or leaves it to its own default. */
    val permissionMode: PermissionMode?,
    val checkout: CheckoutChoice,
) {
    /**
     * The request Start sends for a new channel in [project] (when [channel]
     * is null) or a new agent in [channel]; null while something it needs is
     * missing or doesn't fit.
     */
    fun request(project: String, channel: String?, title: String, branch: String, prompt: String): StartRequest? {
        val provider = provider ?: return null
        val kind = kind ?: return null
        if (prompt.isBlank() || promptProblem(prompt) != null) return null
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
        return StartRequest(place, kind, provider.id, permissionMode?.id, prompt, provider.model, provider.reasoning)
    }
}

/**
 * What the sheet shows while [agent] may have started and is asked for
 * again as it was: that agent, whatever the computer offers now, so the
 * person sees what a retry sends.
 */
fun ResolvedStart.fixedTo(agent: AgentChoice): ResolvedStart {
    val offered = providers.firstOrNull { it.id == agent.provider }
    val provider = (offered ?: StartProvider(agent.provider, surfaces = listOf(agent.surface)))
        .copy(model = agent.model, reasoning = agent.reasoning)
    val mode = agent.permissionMode?.let { id -> provider.permissionModes.firstOrNull { it.id == id } ?: PermissionMode(id) }
    // A mode no longer offered is shown all the same, as the one sent.
    val shown = provider.copy(permissionModes = provider.permissionModes + listOfNotNull(mode?.takeIf { it !in provider.permissionModes }))
    return copy(
        providers = providers.map { if (it.id == shown.id) shown else it } + listOfNotNull(shown.takeIf { offered == null }),
        kinds = (kinds + agent.surface).distinct(),
        kind = agent.surface,
        provider = shown,
        permissionMode = mode,
    )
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

/** The model and reasoning a new agent of [this] provider starts on, as the sheet shows them, such as "haiku · low"; null when it leaves both to the provider. */
val StartProvider.modelLabel: String? get() = modelLabel(model, reasoning)

/** The model and reasoning [this] agent was asked for on, as [StartProvider.modelLabel] showed them. */
val AgentChoice.modelLabel: String? get() = modelLabel(model, reasoning)

private fun modelLabel(model: String?, reasoning: String?): String? = listOfNotNull(model, reasoning).joinToString(" · ").ifEmpty { null }

/** The kinds [this] provider starts as that the sheet offers. */
val StartProvider.kinds: List<Surface> get() = StartKinds.filter { it in surfaces }

/** Whether the sheet offers a choice of checkout: in a Git project, or one with worktrees. */
fun WorkOptions.offersCheckouts(): Boolean = canCreateWorktrees || worktrees.isNotEmpty()
