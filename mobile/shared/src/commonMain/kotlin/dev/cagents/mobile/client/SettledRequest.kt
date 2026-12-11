package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.Item
import kotlinx.serialization.Serializable

/** How the person settled a request. */
@Serializable
enum class SettledOutcome(val heading: String) {
    Allowed("Allowed"),
    Denied("Denied"),
    Answered("Answered"),
    Declined("Declined"),
    PlanApproved("Plan approved"),
    PlanDeclined("Plan not approved"),
}

/**
 * A request this phone answered, kept so its transcript still says what was
 * asked and what the person answered once the request is gone. The computer
 * doesn't record the answer in the conversation, so the phone remembers it.
 */
@Serializable
data class SettledRequest(
    val session: String,
    val request: String,
    /** The transcript item it was answered after, which it stays beneath; null when there was none. */
    val after: String?,
    val outcome: SettledOutcome,
    /** What was asked, in a line: the command, the question, or the request's headline. */
    val subject: String,
    /** Whether [subject] is a command, shown as code. */
    val command: Boolean = false,
    /**
     * What was answered beyond [outcome]: the chosen answers to a question,
     * or the grant's own words, such as "Allow for session". Empty when the
     * outcome says it all.
     */
    val answer: String = "",
    /** The note sent with the answer to the agent. */
    val note: String = "",
    /** When it was answered, in Unix milliseconds. */
    val at: Long = 0,
) {
    /**
     * Whether [other] records the same answer: the same request, answered
     * after the same item. A provider may number a restarted agent's
     * requests from the start again, and that later request, answered
     * further on, is another answer.
     */
    fun sameAnswerAs(other: SettledRequest): Boolean =
        session == other.session && request == other.request && after == other.after

    companion object {
        /**
         * How long after its answer an entry gives way to a pending request
         * of the same id: until the computer takes the answered request
         * away, its card shows instead. A pending request of an older one's
         * id is another, by a provider that numbers requests again.
         */
        const val SETTLING_MS: Long = 60_000

        /**
         * What answering [decision] of [session] with [action], [answers]
         * and [note] settled, beneath the transcript's item [after].
         */
        fun of(
            session: String,
            decision: Decision,
            action: Choice,
            answers: List<FieldAnswer>,
            note: String,
            after: String?,
            at: Long,
        ): SettledRequest {
            val refused = action.stake == Stake.Refuse
            val outcome = when (decision.kind) {
                DecisionKind.Plan -> if (refused) SettledOutcome.PlanDeclined else SettledOutcome.PlanApproved
                DecisionKind.Question, DecisionKind.Consent -> if (refused) SettledOutcome.Declined else SettledOutcome.Answered
                DecisionKind.Approval -> if (refused) SettledOutcome.Denied else SettledOutcome.Allowed
            }
            val command = decision.material?.takeIf { it.isCommand }?.text
            val subject = when {
                command != null -> command.lineSequence().first { it.isNotBlank() }.trim()
                decision.kind == DecisionKind.Plan -> decision.request.title.ifBlank { "The plan" }
                else -> decision.headline
            }
            val answer = when (outcome) {
                SettledOutcome.Answered -> said(decision, answers)
                // The grant's breadth, in the provider's words; allowing once needs none.
                SettledOutcome.Allowed -> action.label.takeIf { action.stake == Stake.Session }.orEmpty()
                SettledOutcome.PlanApproved -> action.label
                else -> ""
            }
            return SettledRequest(
                session = session,
                request = decision.request.id,
                after = after,
                outcome = outcome,
                subject = subject,
                command = command != null,
                answer = answer,
                note = note.trim(),
                at = at,
            )
        }

        /** The answers sent, by their labels, with a secret's withheld. One question's answers stand alone. */
        private fun said(decision: Decision, answers: List<FieldAnswer>): String {
            val byField = decision.fields.associateBy { it.id }
            val parts = answers.filter { it.values.isNotEmpty() }.map { answer ->
                val field = byField[answer.field]
                val values = if (field?.secret == true) {
                    "(hidden)"
                } else {
                    answer.values.joinToString(", ") { value ->
                        field?.choices?.firstOrNull { it.id == value }?.label?.ifBlank { null } ?: value
                    }
                }
                field?.label?.takeIf { it.isNotBlank() && answers.size > 1 }?.let { "$it: $values" } ?: values
            }
            return parts.joinToString("; ")
        }
    }
}

/** One row of a transcript: an item the computer sent, or a request this phone settled. */
sealed interface TranscriptRow {
    val key: String

    data class Of(val item: Item) : TranscriptRow {
        override val key: String get() = item.id
    }

    data class Settled(val request: SettledRequest) : TranscriptRow {
        override val key: String get() = "settled/${request.request}/${request.after}/${request.at}"
    }
}

/**
 * [items] in order, with each of [settled] beneath the item it was answered
 * after. One just answered, [now], whose request still [pending] isn't
 * shown yet: until the computer takes the request away, its card shows
 * instead ([SettledRequest.SETTLING_MS]). One whose item the transcript no
 * longer holds, such as before what was loaded, isn't shown either; one
 * answered before any item leads.
 */
fun transcriptRows(
    items: List<Item>,
    settled: List<SettledRequest>,
    pending: Set<String>,
    now: Long,
): List<TranscriptRow> {
    val shown = settled.filter { it.request !in pending || now - it.at >= SettledRequest.SETTLING_MS }
    if (shown.isEmpty()) return items.map(TranscriptRow::Of)
    val beneath = shown.filter { it.after != null }.sortedBy { it.at }.groupBy { it.after }
    return buildList(items.size + shown.size) {
        shown.filter { it.after == null }.sortedBy { it.at }.forEach { add(TranscriptRow.Settled(it)) }
        for (item in items) {
            add(TranscriptRow.Of(item))
            beneath[item.id]?.forEach { add(TranscriptRow.Settled(it)) }
        }
    }
}
