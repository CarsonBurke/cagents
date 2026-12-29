package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.Controls
import dev.cagents.mobile.protocol.ModelChoice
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
    SendNow.Declined -> "Nothing could go early; the queue goes when this turn ends"
    SendNow.Unknown, null -> null
}

/**
 * What the queue is, and when it goes: [withAgent] messages at the agent's next step, and [waiting] ones after this
 * turn, or when the person sends them if none runs.
 */
fun queueTitle(waiting: Int, withAgent: Int, busy: Boolean): String = when {
    waiting == 0 && withAgent == 1 -> "Queued for the agent's next step"
    waiting == 0 -> "$withAgent queued for the agent's next step"
    withAgent > 0 -> "$withAgent queued for the agent's next step, $waiting " + if (busy) "for after this turn" else "waiting for you"
    !busy -> "$waiting queued, waiting for you"
    waiting == 1 -> "Queued for after this turn"
    else -> "$waiting queued for after this turn"
}

/** The label of the control that sends the [waiting] messages now, beside any [withAgent] ones it has nothing to do for. */
fun sendQueueNowLabel(waiting: Int, withAgent: Int): String = when {
    withAgent > 0 -> "Send $waiting now"
    waiting == 1 -> "Send now"
    else -> "Send all $waiting now"
}
