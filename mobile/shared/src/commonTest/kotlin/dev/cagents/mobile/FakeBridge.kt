package dev.cagents.mobile

import dev.cagents.mobile.client.BridgeTransport
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.LineChannel
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.ClosedReceiveChannelException
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlin.test.assertEquals
import kotlin.time.TimeMark

/**
 * Stands in for SSH and `cagents daemon bridge --mobile`: each connection the
 * app opens arrives at [accept], where the test plays the bridge's part line
 * by line.
 */
class FakeBridge : BridgeTransport {
    private val incoming = Channel<FakeConnection>(Channel.UNLIMITED)

    /** Failures the next opens throw, in order, before connections succeed again. */
    val refusals = ArrayDeque<ConnectFailure>()
    var opens = 0
        private set

    /** How many of the next opens never return, as one stuck looking up a name would. */
    var hangs = 0

    override suspend fun open(): LineChannel {
        opens++
        if (hangs > 0) {
            hangs--
            awaitCancellation()
        }
        refusals.removeFirstOrNull()?.let { throw it }
        return FakeConnection().also { incoming.send(it) }.clientSide
    }

    suspend fun accept(): FakeConnection = incoming.receive()

    /** Accepts a connection and completes the handshake, from a computer serving [features]. */
    suspend fun acceptWelcomed(vararg features: String, service: String? = null, now: Long? = null): FakeConnection = accept().apply {
        val hello = next()
        assertEquals("hello", hello["type"]!!.jsonPrimitive.content)
        assertEquals(1, hello["api_min"]!!.jsonPrimitive.int)
        val served = if (features.isEmpty()) "" else features.joinToString(",", ""","features":[""", "]") { "\"$it\"" }
        val clock = now?.let { ""","now":$it""" }.orEmpty()
        val named = service?.let { ""","service":"$it"""" }.orEmpty()
        send("""{"type":"welcome","api":1,"server_version":"0.2.3","host":"workstation","later_field":true$served$named$clock}""")
    }
}

class FakeConnection {
    private val toServer = Channel<String>(Channel.UNLIMITED)
    private val toClient = Channel<String>(Channel.UNLIMITED)
    private val closed = CompletableDeferred<Unit>()
    private val writing = Mutex()

    /** Simulates a socket write that can only be interrupted by closing the transport. */
    var stallPingWrite = false

    /** Holds a photo's write up until it completes, as a slow link would; [drain] says that some of it left. */
    var photoLeaves: CompletableDeferred<Unit>? = null

    /** When bytes the app sent last left, as the transport would see it; set by [drain]. */
    private var drained: TimeMark? = null

    /** A read the app's own close interrupts throws, as SSH's does, rather than ending the stream. */
    var closingFailsReads = false

    /** When part of a line last moved, as the transport would see it; set by [trickle]. */
    private var activity: TimeMark? = null

    val clientSide = object : LineChannel {
        override val lastActivity: TimeMark? get() = activity
        override val lastWritten: TimeMark? get() = drained

        override suspend fun readLine(): String? = toClient.receiveCatching().getOrNull()
            ?: if (closingFailsReads && closed.isCompleted) throw ConnectFailure.Network("Socket closed") else null
        override suspend fun writeLine(line: String) {
            writing.withLock {
                photoLeaves?.takeIf { "conversation.send_image" in line }?.let { left ->
                    withContext(NonCancellable) {
                        select {
                            left.onAwait { }
                            closed.onAwait { throw ConnectFailure.Network("Socket closed") }
                        }
                    }
                }
                toServer.send(line)
                if (stallPingWrite && Json.parseToJsonElement(line).jsonObject.op == "ping") {
                    withContext(NonCancellable) { closed.await() }
                }
            }
        }

        override fun close() {
            closed.complete(Unit)
            toClient.close()
            toServer.close()
        }
    }

    /** The app's next line, as JSON. */
    suspend fun next(): JsonObject = Json.parseToJsonElement(toServer.receive()).jsonObject

    /** The app's next request, answering any ping on the way with `ok`. */
    suspend fun nextRequest(): JsonObject {
        while (true) {
            val line = next()
            assertEquals("request", line["type"]!!.jsonPrimitive.content)
            if (line.op == "ping") ok(line) else return line
        }
    }

    /** Reads requests until one has [op], answering every request on the way with `ok`. */
    suspend fun expect(op: String): JsonObject {
        while (true) {
            val request = nextRequest()
            if (request.op == op) return request
            ok(request)
        }
    }

    /** Whether the app has written nothing it hasn't read; run the scheduler first. */
    fun isQuiet(): Boolean = toServer.tryReceive().isFailure

    fun send(line: String) {
        toClient.trySend(line)
    }

    /** Part of a long line arrives, at [now], with nothing yet to read. */
    fun trickle(now: TimeMark) {
        activity = now
    }

    /** Part of what the app is sending leaves, at [now]. */
    fun drain(now: TimeMark) {
        drained = now
    }

    fun ok(request: JsonObject) = send("""{"type":"ok","id":${request.id}}""")

    fun error(request: JsonObject, code: String, message: String) =
        send("""{"type":"error","id":${request.id},"error":{"code":"$code","message":"$message"}}""")

    /** The bridge exits: the app reads the end of its output. */
    fun hangUp() {
        toClient.close()
    }

    suspend fun isClosedByClient(): Boolean = try {
        toServer.receive()
        false
    } catch (e: ClosedReceiveChannelException) {
        true
    }
}

val JsonObject.op: String get() = this["op"]!!.jsonPrimitive.content
val JsonObject.id: Long get() = this["id"]!!.jsonPrimitive.long
val JsonObject.params: JsonObject get() = this["params"]!!.jsonObject
