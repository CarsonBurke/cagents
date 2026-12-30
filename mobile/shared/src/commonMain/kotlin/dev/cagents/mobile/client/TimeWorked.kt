package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.DeliveryKind
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.Role

/**
 * How long the agent worked on an exchange: from the prompt, the first of [items], to its [answer], which comes after
 * them all, or to the last of the work where there is none.
 *
 * Each wait is left out: between the agent's turn ending, by its own words, a stop or a failure, and something else
 * setting it to work again, and while it had a question for the person. Null where a time that takes is missing.
 *
 * The desktop counts it by the same rule (`time_worked` in crates/cagents-ui/src/app/chat_ui/time_worked.rs), and the
 * cases in crates/mobile-api/fixtures/worked-time.json hold both to it.
 */
internal fun timeWorked(items: List<Item>, answer: Item?): Long? {
    var worked = 0L
    // When this stretch of work began, and the latest anyone heard of it.
    var began = items.firstOrNull()?.start ?: return null
    var latest: Long? = null
    // The waits for an answer in this stretch.
    val asked = ArrayList<LongRange>()
    // Whether the agent's turn has ended, and when it did where that is known.
    var over = false
    var ended: Long? = null
    for (item in items.drop(1)) {
        when (partOf(item)) {
            Part.Work -> {
                over = false
                latest = later(latest, item.at)
            }
            Part.Answer -> {
                over = true
                ended = item.at
                latest = later(latest, item.at)
            }
            Part.Question -> {
                over = false
                // One read back from history says only when it was answered. It was asked once the work before it was
                // done.
                item.at?.let { asked += (item.startedAt ?: latest ?: began)..it }
                latest = later(latest, item.at)
            }
            Part.Stop -> {
                ended = item.at ?: ended.takeIf { over } ?: latest
                over = true
            }
            Part.Wake -> if (over) {
                val until = ended ?: return null
                worked += lessWaits(began, until, asked)
                asked.clear()
                // What was queued for the agent can be older than its last words.
                began = maxOf(item.start ?: return null, until)
                latest = began
                over = false
            }
            Part.Steer -> over = false
            Part.Aside -> Unit
        }
    }
    val until = (if (answer != null) answer.start else ended.takeIf { over } ?: latest) ?: return null
    return worked + lessWaits(began, until, asked)
}

/** The time from [began] to [ended] outside [waits], which can overlap. */
private fun lessWaits(began: Long, ended: Long, waits: List<LongRange>): Long {
    var worked = 0L
    var from = began
    for (wait in waits.sortedBy { it.first }) {
        worked += (minOf(wait.first, ended) - from).coerceAtLeast(0)
        from = maxOf(from, wait.last)
    }
    return worked + (ended - from).coerceAtLeast(0)
}

private val Item.start: Long? get() = startedAt ?: at

private fun later(one: Long?, other: Long?): Long? = if (one != null && other != null) maxOf(one, other) else one ?: other

/** What an item says of whether the agent was at work. */
private enum class Part {
    /** A step, a thought or narration: the agent is at work. */
    Work,

    /** Words or a picture for the person. The agent's turn has ended with them unless more work follows. */
    Answer,

    /** A question to the person, whose answer the agent waited for. */
    Question,

    /** The notice that the turn was stopped, or that it failed. */
    Stop,

    /** What sets an agent whose turn has ended to work again. */
    Wake,

    /** The person's message into work under way. */
    Steer,

    /** Says nothing of it. */
    Aside,
}

private fun partOf(item: Item): Part {
    val body = item.body
    return when {
        body is ItemBody.Delivery -> when {
            item.stopNotice != null -> Part.Stop
            // A reply cut short for the person's next message goes on with it.
            body.summary == CUT_SHORT_NOTICE && body.from.isEmpty() && body.body.isEmpty() -> Part.Aside
            item.role == Role.User || body.delivery == DeliveryKind.Message || body.delivery == DeliveryKind.Report -> Part.Wake
            body.from.startsWith("provider-error:") -> Part.Stop
            // Oh My Pi's jobs and helpers, which end with a notice where they have nothing to report.
            COMMAND_ENDED.matches(body.summary) || body.from.isEmpty() && body.body.isEmpty() && AGENT_ENDED.matches(body.summary) -> Part.Wake
            else -> Part.Aside
        }
        body is ItemBody.Tool && body.name in QUESTIONS -> Part.Question
        isStep(body) -> Part.Work
        item.role == Role.System -> Part.Aside
        item.role == Role.User -> Part.Steer
        body is ItemBody.Text -> when {
            body.thinking -> Part.Work
            body.text.isBlank() -> Part.Aside
            body.commentary -> Part.Work
            else -> Part.Answer
        }
        body is ItemBody.Image -> Part.Answer
        else -> Part.Work
    }
}

/** The tools that ask the person: `asks_the_reader` in src/chat/tool_title.rs. */
private val QUESTIONS = setOf("AskUserQuestion", "ask_question")

/** `CUT_SHORT_NOTICE` in src/chat.rs. */
private const val CUT_SHORT_NOTICE = "This reply was cut short for your next message"

/** How the computer heads the end of a background command, and of an agent's or a workflow's work. */
private val COMMAND_ENDED = Regex("""(Background command |[\s\S]* · )(finished|stopped|failed( \(exit -?\d+\))?)""")
private val AGENT_ENDED = Regex("""(Agent|Workflow) (.* )?(finished|was stopped|failed)""")
