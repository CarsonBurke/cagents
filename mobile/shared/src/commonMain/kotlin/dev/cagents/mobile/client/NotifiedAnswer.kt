package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.QuickAnswer
import kotlin.time.Duration
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json

/**
 * An answer a notification offers, and once the person taps it, gives:
 * [answer] to the request [token] of [session] on [computer], by its ID. It
 * names all of it, since the app may not be running when it is given.
 */
@Serializable
data class NotifiedAnswer(
    val computer: String,
    val session: String,
    val token: String,
    val answer: QuickAnswer,
    /** When it was given, in milliseconds since the epoch; 0 while only offered. */
    val givenAt: Long = 0,
) {
    /**
     * Whether it was given too long before [now] to be what the person still
     * means, as when the phone had no signal: what they saw may be old, and
     * they may have dealt with it since.
     */
    fun expired(now: Long): Boolean = now - givenAt !in 0..LASTS.inWholeMilliseconds

    fun toCall(): Call.AnswerRequest = answer.toCall(session, token)

    fun encode(): String = Json.encodeToString(this)

    companion object {
        private val LASTS = 2.minutes

        fun decode(text: String): NotifiedAnswer? = try {
            Json.decodeFromString<NotifiedAnswer>(text)
        } catch (_: SerializationException) {
            null
        } catch (_: IllegalArgumentException) {
            null
        }

        /** The answers a notification about [entry] on [computer] can take, the one that turns it down first. */
        fun offered(computer: String, entry: AttentionEntry): List<NotifiedAnswer> {
            val session = entry.session?.id ?: return emptyList()
            val token = entry.request?.token ?: return emptyList()
            return entry.answers.map { NotifiedAnswer(computer, session, token, it) }
        }
    }
}

/** Why an answer isn't known to have been given, and whether it can be given [again]. */
data class NotAnswered(val why: String, val again: Boolean) {
    companion object {
        /** [rerun] when it was sent before, without learning how that went. */
        fun of(e: Exception, computer: String, rerun: Boolean = false): NotAnswered {
            val code = (e as? RequestFailed)?.code
            return NotAnswered(
                // Whatever stopped this run says nothing of the one before it.
                when {
                    !rerun -> answerFailure(e, computer)
                    code == ErrorCode.NotFound -> "It may have been answered: your agent no longer waits for this answer."
                    else -> "It may have been answered: sending it was interrupted, and the computer couldn't confirm it."
                },
                // The request it named is gone, or this computer won't take it. Otherwise
                // giving it again is safe: it answers that one request or nothing.
                again = code !in setOf(ErrorCode.NotFound, ErrorCode.NotAllowed, ErrorCode.UnknownOp),
            )
        }
    }
}

/**
 * Connects once through [transport], on a connection of its own, gives
 * [answer] and hangs up once the computer took it. Throws [RequestFailed]
 * when it didn't, and [ConnectFailure] or [ConnectionLost] when it can't be
 * told: only a [ConnectionLost] that isn't `unsent` may have been given.
 */
suspend fun giveAnswer(
    transport: BridgeTransport,
    answer: NotifiedAnswer,
    clientName: String,
    clientVersion: String,
    timeout: Duration = 30.seconds,
) {
    var opened: LineChannel? = null
    var bridge: BridgeSession? = null
    var sent = false
    try {
        withTimeoutOrNull(timeout) {
            val channel = transport.open().also { opened = it }
            val session = BridgeSession(channel, clientName, clientVersion).also { bridge = it }
            session.handshake()
            coroutineScope {
                launch {
                    try {
                        session.run {}
                    } catch (_: ConnectFailure) {
                        // The call below ends with the connection.
                    }
                }
                try {
                    sent = true
                    session.call(answer.toCall())
                } finally {
                    // Ends the reader, which a blocked read would otherwise keep waiting.
                    session.close()
                }
            }
        } ?: throw ConnectionLost("The computer didn't answer within ${timeout.inWholeSeconds} seconds.", unsent = !sent)
    } finally {
        bridge?.close() ?: opened?.close()
    }
}
