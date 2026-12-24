package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.Event
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.RemoteError
import dev.cagents.mobile.protocol.ServerLine
import dev.cagents.mobile.protocol.Welcome
import dev.cagents.mobile.protocol.decodeServerLine
import dev.cagents.mobile.protocol.encodeHello
import dev.cagents.mobile.protocol.encodeRequest
import dev.cagents.mobile.protocol.WireJson
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.sync.withLock
import kotlinx.serialization.SerializationException
import kotlin.time.Duration
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeMark
import kotlin.time.TimeSource

/** The bridge answered a request with an `error`. */
class RequestFailed(val error: RemoteError) : Exception(error.message) {
    val code: ErrorCode get() = error.code
}

/** The connection ended while a request waited for its answer, or there was none to send it on. */
class ConnectionLost(
    message: String,
    /** Whether the request was never sent: there was no connection to send it on. */
    val unsent: Boolean = false,
) : Exception(message)

/**
 * Whether what was asked for may have been done although it failed: its
 * answer was lost on the way, or the computer itself can't tell. Any other
 * failure means that it wasn't.
 */
fun mayHaveBeenDone(e: Throwable?): Boolean = when (e) {
    is RequestFailed -> e.code == ErrorCode.OutcomeUnknown
    is ConnectionLost -> !e.unsent
    else -> false
}

/**
 * One connection's protocol: the handshake, numbered requests and their
 * answers, and the events in between. [run] reads until the connection ends;
 * [call] may be used from any coroutine meanwhile.
 */
class BridgeSession(
    private val channel: LineChannel,
    private val clientName: String,
    private val clientVersion: String,
    private val timeSource: TimeSource = TimeSource.Monotonic,
    /** See [RemoteController]'s. */
    private val ages: TimeSource = timeSource,
) {
    /** When the bridge last sent a line, of any kind. */
    @kotlin.concurrent.Volatile
    var lastHeard: TimeMark = timeSource.markNow()
        private set

    /** [lastHeard] on the clock that people are told ages by. */
    @kotlin.concurrent.Volatile
    var heardAt: TimeMark = ages.markNow()
        private set

    /** When this side last sent a line. */
    @kotlin.concurrent.Volatile
    private var lastSent: TimeMark = timeSource.markNow()

    /** Since when each line other than a check has been leaving, waiting its turn included. */
    private val leaving = MutableStateFlow<Map<Long, TimeMark>>(emptyMap())

    /** When a line last took a while to leave: the end of it may still be on its way. */
    @kotlin.concurrent.Volatile
    private var lastHeldUp: TimeMark? = null

    /** What its messages go to, as the computer names it, once it has answered; null when it can't be asked after one. */
    @kotlin.concurrent.Volatile
    var service: String? = null
        private set

    /** What the computer drew for this connection for the phone to sign, once it has answered; see [dev.cagents.mobile.protocol.PushProof]. */
    @kotlin.concurrent.Volatile
    var challenge: String? = null
        private set

    private val lock = Mutex()
    private var nextId = 1L
    private val pending = HashMap<Long, CompletableDeferred<ServerLine.Ok>>()
    private var ended: String? = null
    private val over = CompletableDeferred<Unit>()

    /** Sends `hello` and reads `welcome`, or throws [ConnectFailure.Refused] or [ConnectFailure.Network]. */
    suspend fun handshake(): Welcome {
        channel.writeLine(encodeHello(clientName, clientVersion))
        while (true) {
            val line = channel.readLine()
                ?: throw ConnectFailure.Network("The computer closed the connection before cagents answered.")
            if (line.isBlank()) continue
            return when (val decoded = decode(line)) {
                is ServerLine.WelcomeLine -> decoded.welcome.also { welcome ->
                    service = welcome.service.takeIf { welcome.supports(Feature.MessageKeys) }
                    challenge = welcome.push?.challenge
                }
                is ServerLine.Error -> throw ConnectFailure.Refused(
                    decoded.error.message,
                    passing = decoded.error.code == ErrorCode.Unavailable || decoded.error.code == ErrorCode.Internal,
                )
                else -> throw ConnectFailure.Refused("cagents answered unexpectedly; update cagents or the app.")
            }
        }
    }

    /**
     * Sends [call] and waits for its `ok`. Throws [RequestFailed] for an
     * `error` answer and [ConnectionLost] when the connection ends first.
     */
    suspend fun call(call: Call): ServerLine.Ok = send(call) {}

    /** Asks whether the computer still answers, as [call] does, running [written] once the question has left. */
    suspend fun ping(written: () -> Unit): ServerLine.Ok = send(Call.Ping, written)

    private suspend fun send(call: Call, written: () -> Unit): ServerLine.Ok {
        val answer = CompletableDeferred<ServerLine.Ok>()
        val id = lock.withLock {
            ended?.let { throw ConnectionLost(it, unsent = true) }
            val id = nextId++
            pending[id] = answer
            id
        }
        try {
            try {
                val asked = timeSource.markNow()
                if (call != Call.Ping) leaving.update { it + (id to asked) }
                try {
                    channel.writeLine(encodeRequest(id, call))
                } finally {
                    leaving.update { it - id }
                }
                val sent = timeSource.markNow()
                lastSent = sent
                if (asked.elapsedNow() >= HELD_UP) lastHeldUp = sent
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                // Half a connection is no connection: end it, so the reader sees it too.
                channel.close()
                throw ConnectionLost(e.message ?: "The connection was lost.")
            }
            written()
            return answer.await()
        } finally {
            // A caller that stopped waiting, such as a timed-out ping, leaves nothing behind.
            if (!answer.isCompleted) withContext(NonCancellable) { lock.withLock { pending.remove(id) } }
        }
    }

    /**
     * Reads lines until the connection ends, handing each event to [onEvent]
     * in order. Returns why it ended, failing every request still waiting.
     */
    suspend fun run(onEvent: suspend (Event) -> Unit): String {
        val reason = try {
            readLoop(onEvent)
        } catch (e: CancellationException) {
            end("The connection was closed.")
            throw e
        } catch (e: ConnectFailure) {
            end(e.message ?: "cagents sent something this app can't read.")
            throw e
        } catch (e: Exception) {
            e.message ?: "The connection was lost."
        }
        end(reason)
        return reason
    }

    private suspend fun readLoop(onEvent: suspend (Event) -> Unit): String {
        var closing: String? = null
        while (true) {
            val line = channel.readLine() ?: return closing ?: "The computer closed the connection."
            lastHeard = timeSource.markNow()
            heardAt = ages.markNow()
            if (line.isBlank()) continue
            val decoded = try {
                decode(line)
            } catch (e: ConnectFailure.Refused) {
                // One unreadable conversation line, such as an item a newer
                // cagents shapes differently, mustn't end the connection; the
                // controller decides what to do about that conversation. Any
                // other line, such as the session list, can't be done without.
                val (session, reset) = conversationOf(line) ?: throw e
                onEvent(Event.Unreadable(session, reset, e.message.orEmpty()))
                continue
            }
            when (decoded) {
                is ServerLine.Ok -> resolve(decoded.id) { it.complete(decoded) }
                is ServerLine.Error -> {
                    val id = decoded.id
                    if (id != null) resolve(id) { it.completeExceptionally(RequestFailed(decoded.error)) }
                }
                is ServerLine.EventLine -> {
                    val event = decoded.event
                    if (event is Event.Closing) closing = event.message
                    onEvent(event)
                }
                is ServerLine.WelcomeLine, is ServerLine.Unknown -> Unit
            }
        }
    }

    private fun decode(line: String): ServerLine = try {
        decodeServerLine(line)
    } catch (e: SerializationException) {
        throw ConnectFailure.Refused("cagents sent something this app can't read: ${e.message}")
    } catch (e: IllegalArgumentException) {
        throw ConnectFailure.Refused("cagents sent something this app can't read: ${e.message}")
    }

    /** The session and reset flag of a `conversation` event line, if it is one. */
    private fun conversationOf(line: String): Pair<String, Boolean>? = runCatching {
        val root = WireJson.parseToJsonElement(line).jsonObject
        if ((root["event"] as? JsonPrimitive)?.contentOrNull != "conversation") return@runCatching null
        val data = root["data"] as? JsonObject ?: return@runCatching null
        val session = (data["session"] as? JsonPrimitive)?.contentOrNull ?: return@runCatching null
        session to ((data["reset"] as? JsonPrimitive)?.booleanOrNull ?: false)
    }.getOrNull()

    private suspend fun resolve(id: Long, settle: (CompletableDeferred<ServerLine.Ok>) -> Unit) {
        lock.withLock { pending.remove(id) }?.let(settle)
    }

    private suspend fun end(reason: String) = withContext(NonCancellable) {
        val waiting = lock.withLock {
            ended = reason
            pending.values.toList().also { pending.clear() }
        }
        waiting.forEach { it.completeExceptionally(ConnectionLost(reason)) }
        over.complete(Unit)
    }

    /** Waits for [settled], or throws [ConnectionLost] once the connection has ended without it. */
    suspend fun awaitUnlessOver(settled: Deferred<Unit>) = select {
        settled.onAwait { }
        over.onAwait { throw ConnectionLost("The connection was lost.", unsent = true) }
    }

    /** How long nothing has arrived from the computer: no line, and no part of one. */
    fun quietFor(): Duration = minOf(lastHeard.elapsedNow(), channel.lastActivity?.elapsedNow() ?: Duration.INFINITE)

    /** When the network last took bytes of a line being written; see [LineChannel.lastWritten]. */
    val lastWritten: TimeMark? get() = channel.lastWritten

    /** Whether something such as a photo is slow to leave, or was less than [recent] ago. */
    fun heldUp(recent: Duration): Boolean =
        leaving.value.values.any { it.elapsedNow() >= HELD_UP } || lastHeldUp?.let { it.elapsedNow() < recent } == true

    /** How long this side has sent nothing. */
    fun silentFor(): Duration = lastSent.elapsedNow()

    /** Whether [close] has been called: nothing read from here on is this connection's to act on. */
    @kotlin.concurrent.Volatile
    var isClosed: Boolean = false
        private set

    fun close() {
        isClosed = true
        channel.close()
    }

    private companion object {
        /** How long a line takes to leave before it counts as held up. */
        val HELD_UP = 1.seconds
    }
}
