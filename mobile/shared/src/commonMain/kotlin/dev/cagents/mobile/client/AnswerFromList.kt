package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.RequestSummary
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

// Answering an agent's request where it is listed, in one tap, without
// opening its conversation.

/** What gives this answer to [request] of [session], naming that request and no later one. */
fun QuickAnswer.toCall(session: String, request: RequestSummary): Call.AnswerRequest =
    toCall(session, checkNotNull(request.token) { "a request answered from a list has a token" })

/** What gives this answer to the request of [session] that [token] names. */
fun QuickAnswer.toCall(session: String, token: String): Call.AnswerRequest = Call.AnswerRequest(
    session = session,
    token = token,
    action = action,
    answers = answers.map { FieldAnswer(it.field, it.values) },
)

/** The connection went while an answer was on its way, and the [dropped] ones waiting behind it were never sent. */
class AnswerLost(val dropped: Int, cause: ConnectionLost) : Exception(cause.message, cause)

/**
 * Answers go one at a time, as the computer takes them. When the connection
 * is lost under one, it may have been given, while those waiting behind it
 * weren't: they are dropped, and one [AnswerLost] tells of them all, as only
 * one message shows at a time. Used from one thread.
 */
class AnswerTurns {
    private val turn = Mutex()
    private var waiting = 0
    private var lost = 0

    /** Runs [give] in its turn, or returns false when it was dropped while it waited. */
    suspend fun take(give: suspend () -> Unit): Boolean {
        val lostBefore = lost
        waiting++
        var waits = true
        try {
            return turn.withLock {
                waiting--
                waits = false
                if (lost != lostBefore) return@withLock false
                try {
                    give()
                } catch (e: ConnectionLost) {
                    if (e.unsent) throw e
                    lost++
                    throw AnswerLost(dropped = waiting, cause = e)
                }
                true
            }
        } finally {
            if (waits) waiting--
        }
    }
}

/**
 * Why an answer from a list didn't go through, for the person, saying where
 * it may have: the computer took the request, but its word was lost. Whether
 * it did comes first, as a notification may cut off the rest.
 */
fun answerFailure(e: Exception, computer: String): String = when {
    e is RequestFailed && e.code == ErrorCode.UnknownOp -> unknownOpHint(computer)
    e is RequestFailed && e.code == ErrorCode.OutcomeUnknown -> "It may have been answered: the computer couldn't confirm it."
    e is RequestFailed && e.code in setOf(ErrorCode.Unavailable, ErrorCode.NotAllowed) ->
        listOfNotNull("Nothing was answered.", e.message?.ifBlank { null }).joinToString(" ")
    e is RequestFailed -> e.message?.ifBlank { null } ?: "The computer refused the answer."
    e is ConnectionLost && !e.unsent -> "It may have been answered: the connection was lost before the computer confirmed it."
    e is AnswerLost -> "It may have been answered: the connection was lost before the computer confirmed it." + when (e.dropped) {
        0 -> ""
        1 -> " The other one you tapped wasn't."
        else -> " The other ${e.dropped} you tapped weren't."
    }
    else -> "Nothing was answered: not connected to the computer."
}
