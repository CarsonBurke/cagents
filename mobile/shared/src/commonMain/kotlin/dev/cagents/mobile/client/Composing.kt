package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.Controls
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.QueuedMessage
import dev.cagents.mobile.protocol.QueueTiming
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.SendNow

// What the composer decides about a draft, apart from how it looks: how a
// message reaches a turn that is running, and what to offer as a command is
// typed. Whether a draft runs a command the computer decides, as the desktop
// does. docs/mobile-api.md#composing.

/**
 * The ways a message can reach a running turn, in the order offered: the
 * first is the default. Steering is the default where the provider steers,
 * as the person chose (#6728). A computer from before `controls` steers and
 * queues as it always did.
 */
fun busyModes(controls: Controls?): List<SendMode> = when (controls) {
    null -> listOf(SendMode.Steer, SendMode.Queue)
    else -> buildList {
        if (controls.steer) add(SendMode.Steer)
        if (controls.queue) add(SendMode.Queue)
        // Neither: the provider takes the message by its own default.
        if (isEmpty()) add(SendMode.Send)
    }
}

/** What Send does in [mode], in the desktop's words: the empty field's hint, and the choice beside Send. */
fun sendModeHint(mode: SendMode): String = when (mode) {
    SendMode.Steer -> "Send while it works"
    SendMode.Queue -> "Send when it's done"
    SendMode.Send -> "Message"
}

/** Send's label in [mode], as the desktop's button names it. */
fun sendLabel(mode: SendMode): String = if (mode == SendMode.Send) "Send message" else sendModeHint(mode)

/** When the message reaches the agent, sent in [mode], beneath its choice. */
fun sendModeDetail(mode: SendMode): String = when (mode) {
    SendMode.Steer -> "The agent reads it at its next step"
    SendMode.Queue -> "Waits for this turn to end"
    SendMode.Send -> "Goes to the agent"
}

private const val COMPACT = "compact"

/** A command or skill offered while one is typed. */
data class Suggestion(
    val name: String,
    val description: String,
    /** As the list shows it: how the message names it. */
    val label: String,
    /** What replaces the draft when it is chosen, ready for arguments. */
    val insert: String,
    val skill: Boolean,
)

/**
 * What to offer while [draft] is a `/` and the start of a name, as the
 * desktop's composer does, best first: the name typed, then those that start
 * with it, then those that contain it, each in the provider's own order. A
 * skill is also found by the provider's spelling of it, and isn't offered
 * where its `/name` would run a command instead. Nothing
 * once the name is followed by a space, or when the computer runs no
 * commands. While a turn runs ([busy]) only skills: a command sent then
 * would reach the agent as words, so commands wait for the turn to end.
 */
fun suggestions(draft: String, catalog: Catalog, controls: Controls?, commands: Boolean, busy: Boolean = false): List<Suggestion> {
    if (!commands || !draft.startsWith('/') || draft.any { it.isWhitespace() }) return emptyList()
    val typed = draft.substring(1)
    val offered = buildList {
        if (!busy) {
            catalog.commands.forEach { add(command(it.name, it.description)) }
            if (controls?.compact == true && catalog.commands.none { it.name.equals(COMPACT, ignoreCase = true) }) {
                add(command(COMPACT, "Summarise the chat to free context"))
            }
        }
        val runs = mapTo(mutableSetOf()) { it.label.lowercase() }
        val named = catalog.skills.groupingBy { it.name }.eachCount()
        catalog.skills.forEach { skill ->
            // Every skill can be named as a command, which the computer rewrites to the provider's spelling.
            val invocation = skill.invocation.ifEmpty { "/${skill.name}" }
            if (invocation.lowercase() in runs) return@forEach
            // Codex's link to a skill is shown by its name, which is enough unless another has it too.
            val linked = invocation.startsWith("[$")
            val label = if (linked) "$${skill.name}" else invocation
            add(Suggestion(skill.name, skill.description, label, "${if (linked && named[skill.name] == 1) label else invocation} ", skill = true))
        }
    }
    return offered.mapNotNull { suggestion -> suggestion.rank(typed)?.let { it to suggestion } }.sortedBy { it.first }.map { it.second }
}

/** Whether [draft] opens with it, on its own or with words after it. */
fun Suggestion.opens(draft: String): Boolean {
    val word = insert.trimEnd()
    // The computer reads a command in any case, and a skill only as it is spelled.
    return draft.startsWith(word, ignoreCase = !skill) && draft.getOrNull(word.length)?.isWhitespace() != false
}

private fun command(name: String, description: String) = Suggestion(name, description, "/$name", "/$name ", skill = false)

/** How well [typed] names it, 0 being best, or null where it doesn't. */
private fun Suggestion.rank(typed: String): Int? = listOf(name, label.drop(1)).mapNotNull {
    when {
        it.equals(typed, ignoreCase = true) -> 0
        it.startsWith(typed, ignoreCase = true) -> 1
        it.contains(typed, ignoreCase = true) -> 2
        else -> null
    }
}.minOrNull()

/**
 * Whether the computer takes [draft], sent outright, for a command, which
 * can't carry photos or files, by the names it lists. It decides itself once
 * the message is there; this spares sending files ahead of one it refuses.
 */
fun runsCommand(draft: String, catalog: Catalog, controls: Controls?, commands: Boolean): Boolean {
    val words = draft.trim()
    if (!commands || !words.startsWith('/')) return false
    val name = words.drop(1).takeWhile { !it.isWhitespace() }
    if (name.isEmpty() || name.startsWith('/')) return false
    return (controls?.compact == true && name.equals(COMPACT, ignoreCase = true)) ||
        catalog.commands.any { it.name.trimStart('/').equals(name, ignoreCase = true) }
}

/**
 * The reasoning level to ask for with [model]: the current one where the new
 * model offers it, or none, which leaves the provider's default.
 */
fun reasoningFor(model: ModelChoice, current: String?): String? = current?.takeIf { it in model.reasoning }

/** A reasoning level as the desktop names it: `xhigh` is "Extra high". */
fun reasoningLabel(level: String): String =
    if (level.lowercase() == "xhigh") "Extra high" else level.replaceFirstChar { it.uppercase() }

/** How a request to send the queue now stands, for the person, while it matters. */
fun sendNowCaption(state: SendNow?): String? = when (state) {
    SendNow.Requested -> "Sending the queue…"
    SendNow.Delivering -> "The agent is taking the queue now"
    SendNow.Stopped -> "Stopped the turn to send the queue"
    SendNow.Declined -> "The agent couldn’t take the queue early"
    SendNow.Unknown, null -> null
}

/**
 * When each message goes, separately from whether the computer can still
 * take it back. A steer goes at the next step even while it can be removed.
 */
class QueueSummary(state: ConversationState) {
    private val busy = state.busy
    private val size = state.queued.size
    private val withAgent = state.queued.count { it.withAgent }
    private val common = state.queued.firstOrNull()?.let(::schedule)?.takeIf { time ->
        state.queued.all { schedule(it) == time }
    }

    // A stop can take a steer back while the provider still reports a busy turn.
    private val changing = state.standing == AgentStanding.Stopping || when (state.sendNow) {
        SendNow.Requested, SendNow.Delivering, SendNow.Stopped -> true
        SendNow.Declined, SendNow.Unknown, null -> false
    }

    /** An older computer says only whether the agent already has the message. */
    private fun schedule(message: QueuedMessage): QueueTiming = when {
        message.withAgent -> QueueTiming.NextStep
        message.timing != null -> message.timing
        busy -> QueueTiming.NextTurn
        else -> QueueTiming.Held
    }

    /** Give the timing once if it is known and applies to every row. */
    val title: String = if (changing) "$size queued" else {
        val count = if (size == 1) "Queued" else "$size queued"
        when (common) {
            QueueTiming.NextStep -> "$count for the agent's next step"
            QueueTiming.NextTurn -> if (busy) "$count for after this turn" else "$count for the next turn"
            QueueTiming.AfterCompaction -> "$count for after compaction"
            QueueTiming.Held -> "$size queued, waiting for you"
            QueueTiming.Unknown, null -> "$size queued"
        }
    }

    fun timing(message: QueuedMessage): String? {
        if (changing || common != null) return null
        return when (schedule(message)) {
            QueueTiming.NextStep -> "Next step"
            QueueTiming.NextTurn -> if (busy) "After this turn" else "Next turn"
            QueueTiming.AfterCompaction -> "After compaction"
            QueueTiming.Held -> "Waiting for you"
            QueueTiming.Unknown -> null
        }
    }

    /** Send now includes a steer but can do nothing for messages already with the agent. */
    val sendNowLabel: String? = when {
        changing || withAgent == size -> null
        withAgent > 0 -> "Send ${size - withAgent} now"
        size == 1 -> "Send now"
        else -> "Send all $size now"
    }
}
