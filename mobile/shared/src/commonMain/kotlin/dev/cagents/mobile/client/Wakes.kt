package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Event
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Welcome
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import kotlin.time.Duration
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds

/**
 * What a push wake from the computer says happened, from its decrypted
 * payload, `<kind>:<random>`. The payload says nothing else: the phone asks
 * the computer what there is.
 */
enum class WakeKind {
    /** An agent needs the person. */
    Needed,

    /** An agent finished. */
    Finished,

    /** Something that needed the person was dealt with. */
    Cleared;

    companion object {
        /** The kind [payload] names, or null for one this app doesn't know. */
        fun of(payload: String): WakeKind? = when (payload.substringBefore(':')) {
            "n" -> Needed
            "d" -> Finished
            "c" -> Cleared
            else -> null
        }
    }
}

/**
 * The wakes received and checked. Each wake counts in [received];
 * [neededAt] is the count at the latest wake saying an agent needs the
 * person, and [checkedThrough] the count when the last check began, so
 * any wake past it is still to check. [lastCheckAt] is when that check
 * began, in milliseconds since the epoch.
 */
data class WakeLedger(
    val received: Long = 0,
    val neededAt: Long = 0,
    val checkedThrough: Long = 0,
    val lastCheckAt: Long? = null,
) {
    /** Whether a wake arrived that no check has covered. */
    val pending: Boolean get() = received > checkedThrough

    /** Whether one of those said an agent needs the person. */
    val needsYou: Boolean get() = neededAt > checkedThrough

    fun woken(kind: WakeKind): WakeLedger = (received + 1).let { count ->
        copy(received = count, neededAt = if (kind == WakeKind.Needed) count else neededAt)
    }

    fun checking(now: Long): WakeLedger = copy(lastCheckAt = now)

    fun checked(through: Long): WakeLedger = copy(checkedThrough = maxOf(checkedThrough, through))

    /**
     * How long to wait before the next check, keeping [gap] after the last
     * one began. A clock set back since then waits for nothing.
     */
    fun waitBeforeCheck(now: Long, gap: Duration): Duration {
        val since = (now - (lastCheckAt ?: return Duration.ZERO)).takeIf { it >= 0 } ?: return Duration.ZERO
        return (gap - since.milliseconds).coerceAtLeast(Duration.ZERO)
    }
}

/** Where the [WakeLedger] is kept; [update] applies a change atomically and returns the result. */
fun interface WakeLedgerStore {
    fun update(change: (WakeLedger) -> WakeLedger): WakeLedger
}

/** The computer's sessions and notices, as a woken phone saw them. */
data class Glance(val welcome: Welcome, val sessions: List<Session>, val notices: List<Notice>)

/**
 * Connects once through [transport], on a connection of its own, and reads
 * the session list and notices, then hangs up. Throws [ConnectFailure],
 * [RequestFailed] or [ConnectionLost] when it can't.
 */
suspend fun glance(
    transport: BridgeTransport,
    clientName: String,
    clientVersion: String,
    timeout: Duration = 30.seconds,
): Glance {
    var bridge: BridgeSession? = null
    var opened: LineChannel? = null
    try {
        return withTimeoutOrNull(timeout) {
            val channel = transport.open().also { opened = it }
            val session = BridgeSession(channel, clientName, clientVersion).also { bridge = it }
            val welcome = session.handshake()
            coroutineScope {
                val sessions = CompletableDeferred<List<Session>>()
                val notices = CompletableDeferred<List<Notice>>()
                launch {
                    // A transport that throws on a read the close below
                    // interrupts, as SSH does, ends the reader the same way
                    // as one that hangs up, rather than failing the glance.
                    val ended = try {
                        ConnectionLost(session.run { event ->
                            when (event) {
                                is Event.Sessions -> sessions.complete(event.sessions)
                                is Event.Notifications -> notices.complete(event.notices)
                                else -> Unit
                            }
                        })
                    } catch (e: ConnectFailure) {
                        e
                    }
                    sessions.completeExceptionally(ended)
                    notices.completeExceptionally(ended)
                }
                try {
                    session.call(Call.WatchSessions)
                    session.call(Call.WatchNotifications)
                    Glance(welcome, sessions.await(), notices.await())
                } finally {
                    // Ends the reader, which a blocked read would otherwise keep waiting.
                    session.close()
                }
            }
        } ?: throw ConnectFailure.Network("The computer didn't answer within ${timeout.inWholeSeconds} seconds.")
    } finally {
        bridge?.close() ?: opened?.close()
    }
}

/**
 * Connects once through [transport], on a connection of its own, does [what]
 * with the computer's welcome and a way to call it, and hangs up. Throws
 * [ConnectFailure] or [ConnectionLost] when the computer can't be reached,
 * and what [what] throws, such as [RequestFailed].
 */
suspend fun <T : Any> onOwnConnection(
    transport: BridgeTransport,
    clientName: String,
    clientVersion: String,
    timeout: Duration = 30.seconds,
    what: suspend (welcome: Welcome, call: suspend (Call) -> Unit) -> T,
): T {
    var bridge: BridgeSession? = null
    var opened: LineChannel? = null
    try {
        return withTimeoutOrNull(timeout) {
            val channel = transport.open().also { opened = it }
            val session = BridgeSession(channel, clientName, clientVersion).also { bridge = it }
            val welcome = session.handshake()
            coroutineScope {
                launch {
                    try {
                        session.run {}
                    } catch (_: ConnectFailure) {
                        // The calls below end with the connection.
                    }
                }
                try {
                    what(welcome) { session.call(it) }
                } finally {
                    // Ends the reader, which a blocked read would otherwise keep waiting.
                    session.close()
                }
            }
        } ?: throw ConnectFailure.Network("The computer didn't answer within ${timeout.inWholeSeconds} seconds.")
    } finally {
        bridge?.close() ?: opened?.close()
    }
}

/**
 * What a woken phone does: checks the computer for each run of wakes,
 * keeping [gap] between checks, and shows what it finds.
 *
 * A wake arriving during a check is checked again, up to [maxChecks] in
 * all; then it returns [Outcome.Later] to run again rather than drop it.
 * While the app is in the foreground and connected it doesn't check: it
 * shows the computer live. Open but not connected, as while it retries
 * from a network that can't reach the computer, it checks as it would in
 * the background, so the wake isn't lost.
 *
 * When a check fails after a wake that said an agent needs the person:
 * - if the app's own connection is live by then, [showLive] shows what it
 *   holds, unless the app is open and shows it already;
 * - otherwise [showUnknown] says an agent needs them without saying which,
 *   given whether the app is open.
 */
class WakeCheck(
    private val ledger: WakeLedgerStore,
    private val look: suspend () -> Glance,
    private val show: suspend (Glance) -> Unit,
    private val showUnknown: (inApp: Boolean) -> Unit,
    /** Shows what the app's own live connection holds, as [show] does what a check found. */
    private val showLive: () -> Unit,
    private val inForeground: () -> Boolean,
    /** Whether the app's own connection is live, so what it shows is current. */
    private val live: () -> Boolean,
    private val now: () -> Long,
    private val sleep: suspend (Duration) -> Unit = { delay(it) },
    private val gap: Duration = GAP,
    private val maxChecks: Int = 3,
) {
    sealed interface Outcome {
        data object Done : Outcome

        /** Wakes remain to check; run again after [delay]. */
        data class Later(val delay: Duration) : Outcome
    }

    suspend fun run(): Outcome {
        var checks = 0
        while (true) {
            val current = ledger.update { it }
            if (!current.pending) return Outcome.Done
            if (inForeground() && live()) {
                ledger.update { it.checked(current.received) }
                return Outcome.Done
            }
            val wait = current.waitBeforeCheck(now(), gap)
            if (checks == maxChecks) return Outcome.Later(wait)
            if (wait > Duration.ZERO) {
                // Waited out here, even before the first check: several runs
                // queued by a burst of wakes would otherwise each queue another.
                sleep(wait)
                continue
            }
            ledger.update { it.checking(now()) }
            checks++
            try {
                show(look())
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                if (current.needsYou) {
                    val open = inForeground()
                    when {
                        !live() -> showUnknown(open)
                        !open -> showLive()
                    }
                }
            }
            ledger.update { it.checked(current.received) }
        }
    }

    companion object {
        /** The least time between two checks. */
        val GAP: Duration = 10.seconds
    }
}
