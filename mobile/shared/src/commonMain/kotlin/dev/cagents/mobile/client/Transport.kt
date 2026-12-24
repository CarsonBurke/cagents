package dev.cagents.mobile.client

import kotlin.time.TimeMark

/**
 * A way to reach `cagents daemon bridge --mobile`, such as an SSH connection
 * running it as the remote command.
 */
fun interface BridgeTransport {
    /** Opens a connection, or throws a [ConnectFailure]. */
    suspend fun open(): LineChannel
}

/** A bidirectional stream of text lines. */
interface LineChannel {
    /** The next line without its newline, or null once the other side closed. */
    suspend fun readLine(): String?

    /** Writes [line] and a newline. */
    suspend fun writeLine(line: String)

    /** Closes the connection; a pending [readLine] then returns null or throws. */
    fun close()

    /**
     * When bytes last arrived, partway through a line too, if this channel
     * can tell: a long line on a slow link is still the computer being
     * there. What the phone writes says nothing of the kind.
     */
    val lastActivity: TimeMark? get() = null

    /**
     * When the network last took bytes of a line being written, if this
     * channel can tell. A long line on a slow link takes a while to leave;
     * while it does, the connection is alive.
     */
    val lastWritten: TimeMark? get() = null
}

/**
 * Why a connection couldn't be opened. [retry] says whether trying again
 * without the person changing anything may help.
 */
sealed class ConnectFailure(message: String, cause: Throwable? = null) : Exception(message, cause) {
    abstract val retry: Boolean

    /**
     * The computer couldn't be reached or dropped the connection.
     * [refusedBy] is the address that answered but refused the connection
     * on that port, which says more than an address that never answered.
     */
    class Network(message: String, cause: Throwable? = null, val refusedBy: String? = null) :
        ConnectFailure(message, cause) {
        override val retry get() = true
    }

    /**
     * The computer's host key isn't pinned yet; the person must decide
     * whether to trust it. [host] is the address that presented it.
     */
    class UnknownHostKey(val fingerprint: String, val keyType: String, val host: String = "") :
        ConnectFailure("This computer's identity isn't trusted yet.") {
        override val retry get() = false
    }

    /** The computer at [host] presented a different host key from the one pinned. */
    class HostKeyChanged(val fingerprint: String, val pinned: String, val host: String = "") :
        ConnectFailure("This computer's identity changed since you trusted it.") {
        override val retry get() = false
    }

    /** The computer refused the phone's key. */
    class Unauthorized(message: String) : ConnectFailure(message) {
        override val retry get() = false
    }

    /**
     * The bridge refused to start or speak with this app. A [passing] one
     * may not refuse next time, as when cagents isn't running on the
     * computer yet: it is tried again, as a dropped connection is, rather
     * than waiting for the person.
     */
    class Refused(message: String, private val passing: Boolean = false) : ConnectFailure(message) {
        override val retry get() = passing
    }
}
