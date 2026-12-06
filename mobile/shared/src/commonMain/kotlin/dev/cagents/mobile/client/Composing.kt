package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.Controls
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

/** What Send does with [mode] while a turn runs, said under the field. */
fun busyModeCaption(mode: SendMode): String = when (mode) {
    SendMode.Steer -> "Sends now, steering the agent"
    SendMode.Queue -> "Waits until this turn ends"
    SendMode.Send -> "Sends to the agent"
}

/** The one-tap alternative to [mode], said as the action it takes. */
fun busyModeSwitch(mode: SendMode): String = when (mode) {
    SendMode.Steer -> "Steer instead"
    SendMode.Queue -> "Queue instead"
    SendMode.Send -> "Send instead"
}

private const val COMPACT = "compact"

/** A command or skill offered while one is typed. */
data class Suggestion(
    val name: String,
    val description: String,
    /** What replaces the draft when it is chosen, ready for arguments. */
    val insert: String,
    val skill: Boolean,
)

/**
 * What to offer while [draft] is a `/` and the start of a name, best first:
 * names that start with what is typed, then those that contain it. Nothing
 * once the name is followed by a space, or when the computer runs no
 * commands.
 */
fun suggestions(draft: String, catalog: Catalog, controls: Controls?, commands: Boolean, limit: Int = 8): List<Suggestion> {
    if (!commands || !draft.startsWith('/') || draft.any { it.isWhitespace() }) return emptyList()
    val typed = draft.substring(1)
    val offered = buildList {
        catalog.commands.forEach { add(Suggestion(it.name, it.description, "/${it.name} ", skill = false)) }
        if (controls?.compact == true && catalog.commands.none { it.name.equals(COMPACT, ignoreCase = true) }) {
            add(Suggestion(COMPACT, "Summarise the conversation to free context", "/$COMPACT", skill = false))
        }
        catalog.skills.forEach { skill ->
            if (skill.invocation.isNotEmpty()) add(Suggestion(skill.name, skill.description, "${skill.invocation} ", skill = true))
        }
    }
    val starting = offered.filter { it.name.startsWith(typed, ignoreCase = true) }
    val containing = offered.filter { it !in starting && it.name.contains(typed, ignoreCase = true) }
    return (starting + containing).take(limit)
}

/** How a request to send the queue now stands, for the person, while it matters. */
fun sendNowCaption(state: SendNow?): String? = when (state) {
    SendNow.Requested -> "Sending the queue…"
    SendNow.Delivering -> "The agent is taking the queue now"
    SendNow.Stopped -> "Stopped the turn to send the queue"
    SendNow.Declined -> "Nothing could go early; the queue goes when this turn ends"
    SendNow.Unknown, null -> null
}

/** The label of the control that hands every queued message to the running turn. */
fun sendQueueNowLabel(queued: Int): String = if (queued == 1) "Send now" else "Send all $queued now"
