package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Accounts
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.DetailPage
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.RemoteError
import dev.cagents.mobile.protocol.Event
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.MAX_STAGED_BYTES
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILES
import dev.cagents.mobile.protocol.MAX_UPLOAD_IMAGES
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.IntroducedComputer
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.RequestSummary
import dev.cagents.mobile.protocol.LimitWait
import dev.cagents.mobile.protocol.LimitWaitChange
import dev.cagents.mobile.protocol.MessageOutcome
import dev.cagents.mobile.protocol.MergeOffer
import dev.cagents.mobile.protocol.Stewarding
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.ServerLine
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.SavedConversations
import dev.cagents.mobile.protocol.TerminalHistory
import dev.cagents.mobile.protocol.TerminalScreen
import dev.cagents.mobile.protocol.Welcome
import dev.cagents.mobile.protocol.PullRequestPage
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkChanges
import dev.cagents.mobile.protocol.WorkDone
import dev.cagents.mobile.protocol.WorkNext
import dev.cagents.mobile.protocol.WorkOptions
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.cancelChildren
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.ReceiveChannel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.atomicfu.locks.SynchronizedObject
import kotlinx.atomicfu.locks.synchronized
import kotlin.math.absoluteValue
import kotlin.random.Random
import kotlin.time.Clock
import kotlin.time.Duration
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeMark
import kotlin.time.TimeSource
import kotlin.uuid.ExperimentalUuidApi
import kotlin.uuid.Uuid

sealed interface ConnectionState {
    /** Not connecting: not started, or stopped while the app is in the background. */
    data object Offline : ConnectionState
    /**
     * An attempt is under way. [lastFailure] is why the one before it failed,
     * kept in view while this one runs, so the person learns what is wrong
     * rather than watching an attempt that may take half a minute.
     */
    data class Connecting(val lastFailure: String? = null) : ConnectionState
    data object Connected : ConnectionState

    /**
     * Connected, but the computer has sent nothing for a while with a
     * keepalive waiting on it. It may answer yet, or the connection may be
     * gone, which the keepalive's deadline then decides.
     */
    data object Unresponsive : ConnectionState

    /** The last attempt failed; another follows after a backoff. */
    data class Retrying(val message: String, val attempt: Int, val delay: Duration) : ConnectionState

    /** Trying again won't help until the person acts, such as trusting a host key. */
    data class NeedsAction(val failure: ConnectFailure) : ConnectionState
}

data class RemoteState(
    val connection: ConnectionState = ConnectionState.Offline,
    /** The last computer that answered, kept while reconnecting. */
    val welcome: Welcome? = null,
    /** The person's other computers that let this phone in, as the computer last told. */
    val computers: List<IntroducedComputer> = emptyList(),
    /** Null until the first list arrives. */
    val sessions: List<Session>? = null,
    /**
     * The computer's projects and channels in its sidebar's order, null
     * until they arrive or from a computer whose cagents predates them.
     */
    val projects: List<Project>? = null,
    /** Unacknowledged notices, newest first. */
    val notices: List<Notice> = emptyList(),
    /** The conversations the app follows, by session ID. They are watched again after a reconnect. */
    val conversations: Map<String, Conversation> = emptyMap(),
    /**
     * The conversations left most recently, the last of them last, as they
     * were then. One opened again shows at once while it is sent afresh.
     */
    internal val left: Map<String, Conversation> = emptyMap(),
    /**
     * Whether [sessions] came over the connection that is up now. False
     * from when a connection ends until the next one sends the list again.
     */
    val caughtUp: Boolean = false,
    /**
     * When the computer was last heard from, set once what is shown stopped
     * being [live]: what it shows is as of then.
     */
    val lastHeard: TimeMark? = null,
    /**
     * How many times the computer changed since the app started, counted
     * once what is shown can no longer be the old one's. Whatever the app
     * keeps for each computer follows this, rather than the settings, so
     * nothing of the old computer is kept as the new one's.
     */
    val computerChanges: Int = 0,
    /** The terminal agent the app follows, one at a time as the computer allows; null when none. */
    val terminal: TerminalView? = null,
    /**
     * The branches and pull requests in progress, as of when the app last
     * followed them; null until they first arrive.
     */
    val work: Work? = null,
    /** Why the computer won't list its work, once it has refused to. */
    val workFailure: String? = null,
    /**
     * How far the computer's clock is ahead of the phone's, in milliseconds;
     * 0 while they agree to within a few seconds, or it hasn't said.
     */
    val clockAhead: Long = 0,
) {
    /**
     * Whether what is shown is up to date and an action reaches the
     * computer: connected, answering, and caught up since connecting.
     */
    val live: Boolean get() = connection == ConnectionState.Connected && caughtUp

    /**
     * Whether the computer serves [feature], as the last one that answered
     * said. False before any has, so a control appears only once it would work.
     */
    fun supports(feature: Feature): Boolean = welcome?.supports(feature) == true

    /**
     * Whether the computer answered without [feature], so its cagents needs
     * updating for it. False before any has answered: nothing is known missing.
     */
    fun lacks(feature: Feature): Boolean = welcome?.supports(feature) == false

    /** Whether the computer serves [feature] but not to this phone, until it is paired again. */
    fun withholds(feature: Feature): Boolean = welcome?.withholds(feature) == true
}

/** A terminal agent's screen as the app follows it. */
data class TerminalView(
    val session: String,
    /** The latest screen the computer sent; null until the first arrives. */
    val screen: TerminalScreen? = null,
    /** Whether the computer follows it now, and so can read what is above [screen]. */
    val followed: Boolean = false,
    /** Why it can no longer be followed, once it can't; the last screen stays beside it. */
    val ended: String? = null,
)

data class ControllerConfig(
    val clientName: String = "cagents-android",
    val clientVersion: String = "0.1.0",
    /**
     * How often to check, in the foreground, that the computer still answers.
     * The phone also sends something at least this often, which keeps its
     * watch alive on the computer; see `mobile.phone_watching.v1`.
     */
    val pingInterval: Duration = 10.seconds,
    /** How long a check may wait for its answer before the connection counts as gone. */
    val pingTimeout: Duration = 10.seconds,
    /**
     * How long the computer may stay silent with a check waiting before the
     * app says it isn't answering and holds actions, short of dropping it.
     */
    val unresponsiveAfter: Duration = 3.seconds,
    val backoffStart: Duration = 1.seconds,
    val backoffMax: Duration = 30.seconds,
    /** How long we keep an existing connection if the network stays available in the background. */
    val backgroundGrace: Duration = 30.seconds,
    /** How much longer we keep it for a message whose files are still on their way. */
    val uploadGrace: Duration = 30.minutes,
    /** A connection that lasted this long starts the backoff over when it drops. */
    val stableAfter: Duration = 10.seconds,
    /** How long after the computer couldn't list its work to ask again. */
    val workRetry: Duration = 10.seconds,
    /**
     * How long reaching the computer and starting the bridge may take,
     * whatever it waits on, such as a name lookup that never answers.
     */
    val connectTimeout: Duration = 30.seconds,
    /** How long the bridge, once started, has to answer `hello`. */
    val handshakeTimeout: Duration = 20.seconds,
)

/**
 * Keeps one connection to the bridge, follows the sessions, notifications and
 * open conversations through it, and reconnects with backoff when it drops.
 * Every public function may be called from any thread.
 */
class RemoteController(
    private val scope: CoroutineScope,
    private val transport: BridgeTransport,
    private val config: ControllerConfig = ControllerConfig(),
    private val random: Random = Random.Default,
    private val timeSource: TimeSource = TimeSource.Monotonic,
    /** The phone's own clock, in Unix milliseconds. */
    private val phoneClock: () -> Long = { Clock.System.now().toEpochMilliseconds() },
    /**
     * What the ages people are told count by, such as [RemoteState.lastHeard]:
     * it goes on while the phone sleeps, when [timeSource] may stop.
     */
    private val ages: TimeSource = timeSource,
) : StartRemote {
    private val _state = MutableStateFlow(RemoteState())
    val state: StateFlow<RemoteState> = _state.asStateFlow()

    private var loop: Job? = null
    private var backgroundStop: Job? = null

    /**
     * Held while a connection is stopped, so that stops, restarts and the
     * background's stop take turns: each waits for the one before to have
     * ended its connection.
     */
    private val stopping = Mutex()

    /** Held while the computer reads a page of a transcript detail. */
    private val readingDetail = Mutex()

    /** Conversations opened that haven't been watched since: their next watch starts at the newest items. Guarded by [locked]. */
    private val newlyOpened = HashSet<String>()

    /** Restarts under way, each of which starts the loop once done. Guarded by [locked]. */
    private var restarts = 0

    /**
     * Whether the person may be looking at the app. Only then are its
     * conversations watched: a watching phone counts as someone following
     * them on the computer.
     */
    private val foreground = MutableStateFlow(true)

    /**
     * The terminal the app asks to follow, if any. Each ask is a new
     * [TerminalWant], so asking again for one that ended watches it afresh.
     */
    private val terminalWanted = MutableStateFlow<TerminalWant?>(null)
    private var terminalAsks = 0

    private data class TerminalWant(val session: String, val ask: Int)

    /** How many of the app's screens show work in progress; it is followed while any does. */
    private val workWanted = MutableStateFlow(0)
    private val wake = Channel<Unit>(Channel.CONFLATED)

    /** The attempt to connect under way, until the computer has answered it. Guarded by [locked]. */
    private var attempt: Job? = null

    /** Wakes the current socket's keepalive when the person returns. Guarded by [locked]. */
    private var resumeChecks: Channel<Unit>? = null

    @kotlin.concurrent.Volatile
    private var current: BridgeSession? = null

    /**
     * The current connection's queue of conversations to bring in line with
     * [RemoteState.conversations]. One coroutine works through it, so the
     * watches and unwatches for a session reach the bridge in the order the
     * app asked for them.
     */
    @kotlin.concurrent.Volatile
    private var syncs: Channel<Sync>? = null

    /** A conversation to bring in line, and why. */
    private data class Sync(
        val session: String,
        val kind: SyncKind,
        /** Completes once the computer has answered for it. */
        val settled: CompletableDeferred<Unit>? = null,
    )

    private enum class SyncKind {
        /**
         * Watch it if held and not ended, unwatch it otherwise. In the
         * background every one is unwatched once its requests are answered.
         */
        Settle,

        /**
         * Watch it if held, even when ended or already watched, for a fresh
         * reset. In the background, once the app returns.
         */
        Watch,

        /** Like [Watch], unless the recovery that asked for it was settled meanwhile. */
        Resync,
    }

    /** Conversations watched again to recover, whose updates wait for the reset. Guarded by [locked]. */
    private val resyncing = HashSet<String>()

    /**
     * Recoveries in a row for each conversation, with no update applying
     * cleanly in between. Guarded by [locked].
     */
    private val recoveries = HashMap<String, Int>()

    /**
     * Requests awaiting their answer, for each conversation. It stays
     * watched in the background until they have it: the computer answers
     * a request whose conversation is let go with an error, though it may
     * have done what was asked. Guarded by [locked].
     */
    private val inFlight = HashMap<String, Int>()

    /** Starts connecting, unless already running. */
    fun start() = locked { startLocked() }

    private fun startLocked() {
        // The restart starts it, once the old connection has ended.
        if (restarts > 0) return
        backgroundStop?.cancel()
        backgroundStop = null
        if (loop?.isActive == true) {
            wake.trySend(Unit)
            return
        }
        loop = scope.launch { connectLoop() }
    }

    /** Disconnects and stays offline until [start]. */
    suspend fun stop() {
        locked {
            backgroundStop?.cancel()
            backgroundStop = null
        }
        stopping.withLock { disconnect() }
    }

    /**
     * Ends the connection and waits until it has. Not cancellable: a stop
     * given up halfway would leave the old connection running unseen.
     */
    private suspend fun disconnect(onlyIf: () -> Boolean = { true }) = withContext(NonCancellable) {
        val (job, bridge) = locked {
            if (!onlyIf()) return@withContext
            (loop to current).also { loop = null }
        }
        // Cancelled before the close, so the loop doesn't take the closed
        // connection for a dropped one and connect again meanwhile, by then
        // perhaps to another computer.
        job?.cancel()
        // Closing an SSH channel can block on the network; keep it off the caller's thread.
        withContext(Dispatchers.Default) { bridge?.close() }
        job?.join()
        // Unless a connection was started meanwhile, such as on returning to the app.
        locked { if (loop == null) _state.update { it.copy(connection = ConnectionState.Offline) } }
    }

    /**
     * Drops the connection and connects afresh, such as after the settings
     * changed. When [computerChanged], it first forgets what the last
     * computer sent, its sessions, notices and name, and the conversations
     * followed there, so none of it shows as the new computer's or is
     * watched there.
     */
    suspend fun restart(computerChanged: Boolean = false) = withContext(NonCancellable) {
        // Not cancellable: given up halfway, it would leave no connection.
        locked {
            restarts++
            backgroundStop?.cancel()
            backgroundStop = null
        }
        // Hidden at once, while the old connection closes, so nothing of it
        // can be opened meanwhile.
        if (computerChanged) {
            terminalWanted.value = null
            _state.value = RemoteState(connection = ConnectionState.Connecting(), computerChanges = _state.value.computerChanges)
        }
        stopping.withLock {
            disconnect()
            locked {
                // Again, for what the old connection sent as it closed.
                if (computerChanged) {
                    resyncing.clear()
                    recoveries.clear()
                    _state.value = RemoteState(computerChanges = _state.value.computerChanges + 1)
                }
                restarts--
                startLocked()
            }
        }
    }

    /** Skips the remaining backoff, such as when the network comes back. */
    fun retryNow() {
        if (loop?.isActive == true) wake.trySend(Unit) else start()
    }

    /**
     * Follows the app going to the background and back. In the background
     * overview watches stop at once, and open conversations stop once their
     * requests are answered. An existing connection can stay open for
     * [ControllerConfig.backgroundGrace], and longer while files go to the
     * computer. Coming back resumes the watches and, if [connect], starts or
     * wakes the connection loop.
     */
    fun setForeground(foreground: Boolean, connect: Boolean = true) {
        locked {
            val returned = foreground && !this.foreground.value
            this.foreground.value = foreground
            if (returned) resumeChecks?.trySend(Unit)
        }
        if (foreground) {
            if (connect) start()
        } else {
            locked {
                backgroundStop?.cancel()
                backgroundStop = scope.launch {
                    delay(config.backgroundGrace)
                    withTimeoutOrNull(config.uploadGrace) { uploading.first { it == 0 } }
                    val self = coroutineContext.job
                    // A newer lifecycle event may have already superseded this timer.
                    stopping.withLock {
                        disconnect(onlyIf = { backgroundStop === self && !this@RemoteController.foreground.value })
                    }
                }
            }
        }
        // Settles each one by whether it is wanted now, after a quick switch
        // away and back, which may be no change at all.
        _state.value.conversations.keys.forEach { sync(it, SyncKind.Settle) }
    }

    /**
     * Checks at once that the connection still answers, as when the phone's
     * network changed under it, rather than waiting for the next keepalive.
     */
    fun checkConnection() = locked { resumeChecks?.trySend(Unit) }

    /**
     * Starts the attempt to connect under way over, as when the phone's
     * network changed: it would wait out its deadline on the old one. False,
     * doing nothing, when none is.
     */
    fun restartAttempt(): Boolean {
        val under = locked { attempt.also { attempt = null } } ?: return false
        under.cancel()
        return true
    }

    /** Follows a conversation, now and after every reconnect. */
    fun open(session: String) {
        var added = false
        _state.update { state ->
            if (session in state.conversations) return@update state
            added = true
            val held = state.left[session]?.askingOnly(state.sessions?.firstOrNull { it.id == session }?.request?.id)
            state.copy(
                conversations = state.conversations + (session to (held ?: Conversation(session))),
                left = state.left - session,
            )
        }
        if (!added) return
        locked { newlyOpened += session }
        sync(session, SyncKind.Watch)
    }

    /** Stops following a conversation. */
    fun close(session: String) {
        _state.update { state ->
            val held = state.conversations[session] ?: return@update state
            state.copy(conversations = state.conversations - session, left = leaving(state, held))
        }
        locked {
            resyncing -= session
            recoveries -= session
            newlyOpened -= session
        }
        sync(session, SyncKind.Settle)
    }

    /**
     * [RemoteState.left] with [held] in it, unless there is nothing of it to
     * show. Its checkpoint isn't kept: only what the next watch shows is read.
     */
    private fun leaving(state: RemoteState, held: Conversation): Map<String, Conversation> {
        if (!held.loaded || held.ended != null) return state.left
        val kept = held.markedStale(lastCurrent()).copy(readCheckpoint = null)
        val left = state.left + (held.session to kept)
        return if (left.size > KEPT_CONVERSATIONS) left - left.keys.first() else left
    }

    /**
     * This without its requests but [request], the one the list names: the
     * list is newer, and any other may have been answered since.
     */
    private fun Conversation.askingOnly(request: String?) =
        copy(state = state.copy(requests = state.requests.filter { it.id == request }))

    /** Asks for an ended conversation again. */
    fun rewatch(session: String) {
        if (session !in _state.value.conversations) return
        locked { recoveries -= session }
        sync(session, SyncKind.Watch)
    }

    /**
     * Follows [session]'s terminal screen, in place of any other, while the
     * app is in the foreground and after every reconnect. Asked again once it
     * ended, it tries afresh.
     */
    fun watchTerminal(session: String) {
        val keep = _state.value.terminal?.takeIf { it.session == session && it.ended == null }
        if (keep != null && terminalWanted.value?.session == session) return
        _state.update { it.copy(terminal = TerminalView(session, screen = it.terminal?.takeIf { held -> held.session == session }?.screen)) }
        terminalWanted.value = TerminalWant(session, locked { ++terminalAsks })
    }

    /** Stops following [session]'s terminal, unless another has taken its place. */
    fun unwatchTerminal(session: String) {
        if (terminalWanted.value?.session != session) return
        terminalWanted.value = null
        _state.update { state -> if (state.terminal?.session == session) state.copy(terminal = null) else state }
    }

    /**
     * Reads what the terminal the app follows printed: its newest rows, its
     * screen's included, or those [above] a page read before. Only while the
     * terminal is [followed][TerminalView.followed].
     */
    suspend fun readTerminalHistory(session: String, above: String?): TerminalHistory {
        val bridge = current ?: throw ConnectionLost("Not connected to the computer.")
        return bridge.call(Call.ReadTerminalHistory(session, above)).history
            ?: throw RequestFailed(RemoteError(ErrorCode.Internal, "The computer sent no terminal output."))
    }

    /**
     * Follows the computer's work in progress ([RemoteState.work]) while the
     * app is in the foreground, now and after every reconnect, until
     * [unwatchWork] has been called as many times.
     */
    fun watchWork() = workWanted.update { it + 1 }

    fun unwatchWork() = workWanted.update { maxOf(0, it - 1) }

    private fun sync(session: String, kind: SyncKind) {
        syncs?.trySend(Sync(session, kind))
    }

    /**
     * Sends [text] with [images]. One photo goes as `conversation.send_image`,
     * which every computer serving [Feature.ConversationDetails] takes; more
     * need [Feature.MultipleImages]. Without it they are refused here, sending
     * nothing: a computer from before it may close the connection on a line
     * of several photos rather than answer [ErrorCode.UnknownOp].
     *
     * With a [key], a fresh UUID, [messageOutcome] can later say what became
     * of it. [goes] runs right before the message does, with what it goes to,
     * which that needs, or null when the computer can't say.
     */
    suspend fun send(
        session: String,
        text: String,
        mode: SendMode,
        images: List<ImageAttachment> = emptyList(),
        key: String? = null,
        goes: suspend (service: String?) -> Unit = {},
    ) {
        if (images.size > 1) {
            if (current == null || _state.value.welcome == null) {
                throw ConnectionLost("Not connected to the computer.", unsent = true)
            }
            if (!_state.value.supports(Feature.MultipleImages)) {
                throw RequestFailed(RemoteError(ErrorCode.UnknownOp, "This computer's cagents takes one photo per message. Update it to send several."))
            }
        }
        if (images.size > MAX_UPLOAD_IMAGES) {
            throw RequestFailed(RemoteError(ErrorCode.BadRequest, "Up to $MAX_UPLOAD_IMAGES photos go with one message."))
        }
        val bridge = current ?: throw ConnectionLost("Not connected to the computer.", unsent = true)
        val named = key.takeIf { bridge.service != null }
        val message = when (images.size) {
            0 -> Call.Send(session, text, mode, named)
            1 -> Call.SendImage(session, text, mode, images.single(), named)
            else -> Call.SendImages(session, text, mode, images, named)
        }
        holding(session) {
            goes(bridge.service)
            bridge.call(message)
        }
    }

    /** What became of the message sent under [key] to [service], as [send] told it. Needs [Feature.MessageKeys]. */
    suspend fun messageOutcome(key: String, service: String): MessageOutcome =
        answer(Call.MessageOutcome(key, service)).message ?: MessageOutcome.Unknown

    /**
     * Sends [text] with [files], and [images], in one message. The files go
     * first, in parts, which [progress] follows from 0 to 1; until it is null
     * nothing has been said to the agent, and cancelling leaves nothing on
     * the computer. When the connection drops while they go, they carry on
     * over the next one from where they were, if the computer serves
     * [Feature.ResumeUploads]. The message itself goes once: when its answer
     * is lost, it isn't tried again here. [key] and [goes] are as in [send].
     */
    suspend fun sendFiles(
        session: String,
        text: String,
        mode: SendMode,
        images: List<ImageAttachment>,
        files: List<OutgoingFile>,
        progress: (Float?) -> Unit,
        key: String? = null,
        goes: suspend (service: String?) -> Unit = {},
    ) {
        if (current != null && _state.value.lacks(Feature.AttachFiles)) {
            throw RequestFailed(RemoteError(ErrorCode.UnknownOp, "This computer's cagents takes no files. Update it to send them."))
        }
        if (images.size > MAX_UPLOAD_IMAGES || files.size > MAX_UPLOAD_FILES || files.sumOf { it.size } > MAX_STAGED_BYTES) {
            throw RequestFailed(RemoteError(ErrorCode.BadRequest, "That is more than goes with one message. Remove a photo or file."))
        }
        holding(session) {
            withStaged(files, session, progress) { bridge, uploads ->
                goes(bridge.service)
                bridge.call(Call.SendFiles(session, text, mode, images, uploads, key.takeIf { bridge.service != null }))
            }
        }
    }

    /**
     * Has the computer hold [files] while [then] asks for what takes them,
     * by the names it gets, on the connection they are on. [progress]
     * follows them from 0 to 1, and is null once they are all there. Where
     * uploads resume, they carry on over the next connection, once it
     * follows [session], if any. What [then] doesn't take is dropped.
     */
    @OptIn(ExperimentalUuidApi::class)
    private suspend fun <T> withStaged(
        files: List<OutgoingFile>,
        session: String?,
        progress: (Float?) -> Unit,
        /** Whether [then] failed because the computer no longer holds them: they go once more, and so does it. */
        lost: (Exception) -> Boolean = { false },
        then: suspend (BridgeSession, uploads: List<String>) -> T,
    ): T {
        val first = current
        if (first == null || _state.value.welcome == null) {
            throw ConnectionLost("Not connected to the computer.", unsent = true)
        }
        val computer = _state.value.computerChanges
        val resumes = _state.value.supports(Feature.ResumeUploads)
        // Fresh each time where the computer drops what an earlier try left.
        val uploads = files.map { if (resumes) it.id else Uuid.random().toString() }
        var bridge: BridgeSession = first
        uploading.update { it + 1 }
        try {
            var again = false
            while (true) {
                val over = bridge
                try {
                    stageFiles(files, uploads, timeSource, resumes, over::call, progress)
                } catch (e: ConnectionLost) {
                    if (!resumes) throw ConnectionLost(e.message.orEmpty(), unsent = true)
                    bridge = reconnected(over, session, computer) ?: throw ConnectionLost(e.message.orEmpty(), unsent = true)
                    continue
                }
                progress(null)
                try {
                    return then(bridge, uploads)
                } catch (e: Exception) {
                    if (again || !lost(e) || _state.value.computerChanges != computer) throw e
                    again = true
                    // Perhaps they were lost with the connection they went over.
                    bridge = current ?: throw e
                }
            }
        } catch (e: Exception) {
            val last = bridge
            // Those the message took are no longer the computer's to drop,
            // and those a lost connection left can still be carried on with.
            if (e !is ConnectionLost && e.cause !is ConnectionLost) scope.launch { runCatching { last.call(Call.DiscardFiles(uploads)) } }
            throw e
        } finally {
            uploading.update { it - 1 }
        }
    }

    /**
     * The next connection to the same [computer] after [lost] ended, once it
     * follows [session], if any, whose message needs that. Null when there
     * won't be one without the person, or not for a long time.
     */
    private suspend fun reconnected(lost: BridgeSession, session: String?, computer: Int): BridgeSession? =
        withTimeoutOrNull(config.uploadGrace) { following(lost, session, computer) }

    private suspend fun following(lost: BridgeSession, session: String?, computer: Int): BridgeSession? {
        var last = lost
        while (true) {
            val state = _state.first { state ->
                state.computerChanges != computer || when (state.connection) {
                    ConnectionState.Offline, is ConnectionState.NeedsAction -> true
                    ConnectionState.Connected -> current.let { it != null && it !== last }
                    else -> false
                }
            }
            val carriesOn = state.computerChanges == computer &&
                state.connection == ConnectionState.Connected && state.supports(Feature.ResumeUploads)
            if (!carriesOn) return null
            last = current ?: continue
            if (session == null) return last
            val followed = CompletableDeferred<Unit>()
            syncs?.trySend(Sync(session, SyncKind.Settle, followed)) ?: continue
            try {
                last.awaitUnlessOver(followed)
                return last
            } catch (_: ConnectionLost) {
                // The one after it, then.
            }
        }
    }

    suspend fun readDetail(request: Call.ReadDetail): DetailPage {
        // The computer reads one at a time, and refuses another meanwhile. One
        // whose reader left is heard out, since it goes on there all the same.
        val page = readingDetail.withLock {
            // Reads can end with their watch when the app goes to the background.
            val bridge = current ?: throw ConnectionLost("Not connected to the computer.")
            withContext(NonCancellable) { bridge.call(request).page }
        }
        if (page == null || page.kind != request.kind || (page.next != null && page.next == request.cursor)) {
            throw RequestFailed(RemoteError(ErrorCode.Internal, "The computer sent an unexpected transcript page."))
        }
        return page
    }

    suspend fun interrupt(session: String) = call(Call.Interrupt(session))
    suspend fun removeQueued(session: String, id: String) = call(Call.RemoveQueued(session, id))
    suspend fun sendQueuedNow(session: String) = call(Call.SendQueuedNow(session))
    suspend fun setModel(session: String, model: String, reasoning: String? = null) =
        call(Call.SetModel(session, model, reasoning))
    suspend fun setPermissionMode(session: String, mode: String) = call(Call.SetPermissionMode(session, mode))
    suspend fun setFastMode(session: String, enabled: Boolean) = call(Call.SetFastMode(session, enabled))
    suspend fun compact(session: String) = call(Call.Compact(session))
    suspend fun loadEarlier(session: String) = call(Call.LoadEarlier(session))
    suspend fun showLatest(session: String, following: Boolean = false) = call(Call.ShowLatest(session, following))
    suspend fun answer(session: String, request: String, action: String, answers: List<FieldAnswer>, note: String = "") =
        call(Call.Answer(session, request, action, answers, note))

    /** Gives [answer], one of [request]'s own, without watching [session]'s conversation. */
    suspend fun answer(session: String, request: RequestSummary, answer: QuickAnswer) = call(answer.toCall(session, request))

    /** Gives an [answer] a notification offered. */
    suspend fun answer(answer: NotifiedAnswer) = call(answer.toCall())

    /** Refresh the read checkpoint without replacing the existing watch. */
    suspend fun refreshConversationForRead(session: String) {
        if (session in _state.value.conversations) {
            callForVisibleConversation(Call.RefreshReadCheckpoint(session))
        }
    }

    suspend fun readConversation(session: String, checkpoint: String) =
        callForVisibleConversation(Call.ReadConversation(session, checkpoint))

    private suspend fun callForVisibleConversation(request: Call.OnSession) {
        if (!foreground.value) return
        try {
            call(request)
        } catch (_: RequestFailed) {
            // Older bridges and a watch that was just closed can refuse this.
        } catch (_: ConnectionLost) {
            // A newly visible reset on the next connection can acknowledge it.
        }
    }

    suspend fun acknowledge(notice: String) {
        call(Call.AcknowledgeNotification(notice))
        _state.update { state -> state.copy(notices = state.notices.filterNot { it.id == notice }) }
    }

    /** Asks the computer to wake this phone, on the connection that drew [challenge]; see [Call.RegisterPush]. */
    suspend fun registerPush(challenge: String, request: Call.RegisterPush) = callSigned(challenge, request)

    /** Asks the computer to stop waking this phone, on the connection that drew [challenge]; see [Call.UnregisterPush]. */
    suspend fun unregisterPush(challenge: String, request: Call.UnregisterPush) = callSigned(challenge, request)

    /** Sends [call] only on the connection whose [challenge] it was signed for: any later one would refuse the phone. */
    private suspend fun callSigned(challenge: String, call: Call) {
        val bridge = current?.takeIf { it.challenge == challenge }
            ?: throw ConnectionLost("The connection this was signed for has ended.", unsent = true)
        bridge.call(call)
    }

    /**
     * What a new agent in [project], or in its [worktree], can start on, and
     * the project's worktrees, with [fresh] once the models are current. See
     * docs/mobile-api.md#starting-work.
     */
    suspend fun workOptions(project: String, worktree: String? = null, fresh: Boolean = false): WorkOptions =
        answer(Call.ReadWorkOptions(project, worktree, fresh)).start ?: throw unexpected("what can start there")

    /** The slash commands and skills a new chat can begin with, as [request] names it. See docs/mobile-api.md#commands-in-a-first-message. */
    suspend fun workCommands(request: Call.ReadWorkCommands): Catalog =
        answer(request).catalog ?: throw unexpected("the commands a chat there can begin with")

    override suspend fun createWorktree(project: String, branch: String): String =
        answer(Call.CreateWorktree(project, branch)).worktree ?: throw unexpected("the worktree it made")

    override suspend fun createChannel(request: Call.CreateChannel): String =
        answer(request).channel ?: throw unexpected("the channel it made")

    override suspend fun startSession(request: Call.StartSession): StartedAgent = startedBy(request)

    override suspend fun startAttached(request: Call.StartAttached): StartedAgent = startedBy(request)

    override suspend fun <T> staged(
        files: List<OutgoingFile>,
        progress: (Float?) -> Unit,
        lost: (Exception) -> Boolean,
        then: suspend (uploads: List<String>) -> T,
    ): T {
        if (current != null && _state.value.lacks(Feature.StartAttachments)) {
            throw RequestFailed(RemoteError(ErrorCode.UnknownOp, "This computer's cagents starts no chat with files. Update it to do so."))
        }
        return withStaged(files, session = null, progress, lost) { _, uploads -> then(uploads) }
    }

    private suspend fun startedBy(request: Call): StartedAgent {
        val ok = answer(request)
        // It answered ok: the agent started, though which isn't known.
        return StartedAgent(ok.agent ?: throw unexpected("the agent it started", ErrorCode.OutcomeUnknown), ok.session)
    }

    /** The pull request of the work [item] as GitHub has it now. */
    suspend fun pullRequest(item: String): PullRequestPage =
        answer(Call.ReadPullRequest(item)).pullRequest ?: throw unexpected("what its pull request says")

    /** What the work [item] changes: the commits of [range], else what its branch has on the computer. */
    suspend fun workChanges(item: String, range: String? = null): WorkChanges =
        answer(Call.ReadWorkChanges(item, range)).changes ?: throw unexpected("what it changes")

    /** One page of a changed file's patch, or of why it has none. */
    suspend fun workFile(request: Call.ReadWorkFile): DetailPage {
        val page = answer(request).page ?: throw unexpected("what changed in it")
        if (page.next != null && page.next == request.cursor) throw unexpected("what changed in it")
        return page
    }

    /** What can be done next with the work [item]; see docs/mobile-api.md#committing-pushing-and-pull-requests. */
    suspend fun workNext(item: String): WorkNext =
        answer(Call.ReadWorkNext(item)).next ?: throw unexpected("what can be done next")

    /** What merging the pull request of the work [item] would do; see docs/mobile-api.md#merging. */
    suspend fun mergeQuestion(item: String, shown: String?): MergeOffer =
        answer(Call.AskMerge(item, shown)).merge ?: throw unexpected("what merging it would do")

    /** Commits, pushes, opens a pull request or merges one, as [step] asks, and says what came of it. */
    suspend fun takeStep(step: Call): WorkDone =
        answer(step).done ?: throw unexpected("what came of it", ErrorCode.OutcomeUnknown)

    /** How a work item stands in the steward queue after [request], which reads or changes that; see docs/mobile-api.md#stewarding. */
    suspend fun stewarding(request: Call): Stewarding =
        answer(request).stewarding ?: throw unexpected("how it stands in the steward queue", ErrorCode.OutcomeUnknown)

    /** What [request] found; see docs/mobile-api.md#saved-conversations. */
    suspend fun searchHistory(request: Call.SearchHistory): SavedConversations =
        answer(request).saved ?: throw unexpected("what it found")

    /** Reopens the conversation [session] has, and says which session runs it now. */
    suspend fun reopenConversation(session: String): String =
        answer(Call.ReopenConversation(session)).session ?: throw unexpected("which session it reopened", ErrorCode.OutcomeUnknown)

    /**
     * Has the computer bring back [session]'s chat, whose agent has ended,
     * and runs [block] with the session it is in once that takes messages,
     * which it may do for [within]. That session is followed meanwhile, from
     * [follow] until [leave]: [open] and [close], unless a screen counts who
     * else follows it. Brought back already, it is only followed.
     */
    suspend fun <T> broughtBack(
        session: String,
        within: Duration,
        follow: (String) -> Unit = ::open,
        leave: (String) -> Unit = ::close,
        block: suspend (String) -> T,
    ): T {
        val back = reopenConversation(session)
        // Held, so that it is still followed when the app goes to the background.
        return holding(back) {
            // Shown already, it shows the chat as it was before.
            val before = _state.value.conversations[back]
            follow(back)
            try {
                if (before != null) rewatch(back)
                val now = withTimeoutOrNull(within) {
                    _state.mapNotNull { it.conversations[back] }.first { now ->
                        now !== before && !now.stale && (now.ended != null || (now.loaded && (now.state.exited || now.state.ready || now.state.busy)))
                    }
                }
                val failed = when {
                    now == null -> "The agent hasn't started yet. Try again in a moment."
                    now.ended != null -> now.ended
                    now.state.exited -> now.state.error ?: "The agent stopped as it started."
                    else -> null
                }
                if (failed != null) throw RequestFailed(RemoteError(ErrorCode.StartFailed, failed))
                block(back)
            } finally {
                leave(back)
            }
        }
    }

    /** Starts the agent that goes on with [request]'s conversation, and says which it is. */
    suspend fun resumeConversation(request: Call.ResumeConversation): StartedAgent {
        val ok = answer(request)
        return StartedAgent(ok.agent ?: throw unexpected("the agent it started", ErrorCode.OutcomeUnknown), ok.session)
    }

    /** The computer's accounts and what each has left; see docs/mobile-api.md#accounts-and-usage-limits. */
    suspend fun readAccounts(): Accounts {
        val accounts = answer(Call.ReadAccounts).accounts ?: throw unexpected("its accounts")
        // An older computer says what time it has only here.
        _state.update { it.copy(clockAhead = clockAhead(accounts.readAt, it.clockAhead)) }
        return accounts
    }

    /** How far the computer's clock is ahead of the phone's when it just said [now]; as it [was] while that is about right. */
    private fun clockAhead(now: Long?, was: Long): Long {
        val ahead = (now ?: return was) - phoneClock()
        // An answer takes a moment to arrive, which is no difference between the clocks.
        return if ((ahead - was).absoluteValue < CLOCKS_AGREE.inWholeMilliseconds) was else ahead
    }

    /** Has new agents start as [choice] says, and says how the accounts then are; null when the computer couldn't read them again. */
    suspend fun setDefaultAccount(choice: DefaultChoice): Accounts? =
        answer(Call.SetDefaultAccount(choice.provider.id, choice.account?.id, choice.revision, choice.account?.login)).accounts

    /** How [session]'s conversation goes on after a usage limit; null when none stops it. */
    suspend fun readLimitWait(session: String): LimitWait? = answer(Call.ReadLimitWait(session)).limit

    /** Changes how it goes on, and says how it does since. */
    suspend fun changeLimitWait(session: String, change: LimitWaitChange): LimitWait? =
        answer(Call.ChangeLimitWait(session, change)).limit

    private fun unexpected(what: String, code: ErrorCode = ErrorCode.Internal) =
        RequestFailed(RemoteError(code, "The computer didn't say $what."))

    private suspend fun call(call: Call) {
        answer(call)
    }

    /** Sends [call] and waits for its `ok`. */
    private suspend fun answer(call: Call): ServerLine.Ok {
        val bridge = current ?: throw ConnectionLost("Not connected to the computer.", unsent = true)
        if (call !is Call.OnSession) return bridge.call(call)
        return holding(call.session) { bridge.call(call) }
    }

    /** How many messages with files are being sent. */
    private val uploading = MutableStateFlow(0)

    /** How many messages' files are on their way, during which the app shouldn't end. */
    val uploads: StateFlow<Int> get() = uploading

    /** Runs [block], keeping [session]'s conversation watched meanwhile, also in the background or once closed. */
    private suspend fun <T> holding(session: String, block: suspend () -> T): T {
        locked { inFlight[session] = (inFlight[session] ?: 0) + 1 }
        try {
            return block()
        } finally {
            val last = locked {
                val left = inFlight.getValue(session) - 1
                if (left == 0) inFlight -= session else inFlight[session] = left
                left == 0
            }
            if (last && (!foreground.value || session !in _state.value.conversations)) sync(session, SyncKind.Settle)
        }
    }

    // -----------------------------------------------------------------------

    /** Whether to connect: the person may be looking, or files are on their way and can carry on. */
    private fun wanted() = foreground.value || uploading.value > 0

    private suspend fun connectLoop() {
        var attempt = 0
        var lastFailure: String? = null
        while (true) {
            if (!wanted()) {
                _state.update { it.copy(connection = ConnectionState.Offline) }
                combine(foreground, uploading) { _, _ -> wanted() }.first { it }
                attempt = 0
                lastFailure = null
            }
            _state.update { it.copy(connection = ConnectionState.Connecting(lastFailure)) }
            var connectedAt: TimeMark? = null
            val failure: ConnectFailure = try {
                ConnectFailure.Network(connectUnlessRestarted { connectedAt = timeSource.markNow() } ?: continue)
            } catch (e: CancellationException) {
                throw e
            } catch (e: ConnectFailure) {
                e
            } catch (e: Exception) {
                ConnectFailure.Network(e.message ?: e::class.simpleName ?: "The connection failed.", e)
            }

            if (!failure.retry) {
                _state.update { it.copy(connection = ConnectionState.NeedsAction(failure)) }
                wake.receive()
                attempt = 0
                lastFailure = null
                continue
            }
            // If the OS takes the network away, retry when the app is visible again.
            if (!wanted()) continue

            val reason = sentence(failure.message)
            lastFailure = reason

            // Only a connection that held starts over; one that drops straight
            // after connecting, again and again, keeps backing off.
            if (connectedAt?.let { it.elapsedNow() >= config.stableAfter } == true) attempt = 0
            attempt++
            val backoff = backoff(attempt)
            _state.update {
                it.copy(connection = ConnectionState.Retrying(reason, attempt, backoff))
            }
            withTimeoutOrNull(backoff) { wake.receive() }
        }
    }

    /** [connectOnce], or null at once when [restartAttempt] ended the attempt. */
    private suspend fun connectUnlessRestarted(onConnected: () -> Unit): String? = coroutineScope {
        val trying = async(start = CoroutineStart.LAZY) {
            try {
                connectOnce(onConnected)
            } catch (e: ConnectFailure) {
                // SSH reports a read that a restart cut short as a failure of its own.
                ensureActive()
                throw e
            }
        }
        locked { attempt = trying }
        try {
            trying.await()
        } catch (_: CancellationException) {
            // Unless it is the whole loop that ends.
            ensureActive()
            null
        } finally {
            locked { if (attempt === trying) attempt = null }
        }
    }

    /** Connects, serves the connection until it ends and returns why it ended. */
    private suspend fun connectOnce(onConnected: () -> Unit): String {
        // Kept as it opens: a timeout or a restart landing just as open() returns would otherwise drop it unclosed.
        var opened: LineChannel? = null
        val channel = try {
            withTimeoutOrNull(config.connectTimeout) { transport.open().also { opened = it } }
        } catch (e: CancellationException) {
            opened?.close()
            throw e
        } ?: run {
            opened?.close()
            throw ConnectFailure.Network(
                "The computer didn't answer within ${config.connectTimeout.inWholeSeconds} seconds. " +
                    "Is it awake, and is this phone on its network or on Tailscale?",
            )
        }
        val bridge = BridgeSession(channel, config.clientName, config.clientVersion, timeSource, ages)
        var queue: Channel<Sync>? = null
        try {
            val welcome = withTimeoutOrNull(config.handshakeTimeout) { bridge.handshake() }
                ?: throw ConnectFailure.Network(
                    "The computer accepted this phone, but cagents there didn't answer within ${config.handshakeTimeout.inWholeSeconds} seconds. " +
                        "Check that cagents is running there, and the command in Settings.",
                )
            onConnected()
            // Before the connection is read, which may tell of more.
            _state.update { it.copy(computers = welcome.computers) }
            // Drain a wake that arrived while connecting, so it doesn't skip a later backoff.
            wake.tryReceive()
            val syncQueue = Channel<Sync>(Channel.UNLIMITED).also { queue = it }
            val resumes = Channel<Unit>(Channel.CONFLATED)
            return coroutineScope {
                val reader = async { bridge.run { event -> handle(bridge, event) } }
                locked {
                    resyncing.clear()
                    recoveries.clear()
                    syncs = syncQueue
                    // Opened before this connection, or while it was being
                    // made; and those closed with a message still on its way.
                    (_state.value.conversations.keys + inFlight.keys).forEach { syncQueue.trySend(Sync(it, SyncKind.Watch)) }
                    current = bridge
                    // From here a changed network is for the keepalive to look into.
                    attempt = null
                    resumeChecks = resumes
                }
                _state.update { it.copy(connection = ConnectionState.Connected, welcome = welcome, clockAhead = clockAhead(welcome.now, it.clockAhead)) }
                launch(start = CoroutineStart.UNDISPATCHED) {
                    watchOverview(
                        bridge, foreground, Call.WatchSessions, Call.UnwatchSessions,
                        // Let go, the list no longer hears what changes there.
                        lettingGo = { outOfDate(bridge) },
                        // Without a list to wait for, there is nothing more to catch up on.
                        refused = { caughtUp(bridge) },
                    )
                }
                launch(start = CoroutineStart.UNDISPATCHED) {
                    watchOverview(bridge, foreground, Call.WatchNotifications, Call.UnwatchNotifications)
                }
                if (welcome.supports(Feature.Work)) {
                    launch(start = CoroutineStart.UNDISPATCHED) {
                        val wanted = combine(workWanted, foreground) { screens, looking -> screens > 0 && looking }
                        watchOverview(
                            bridge, wanted, Call.WatchWork, Call.UnwatchWork,
                            refused = { failure -> _state.update { it.copy(workFailure = failure.message ?: "The computer couldn't list its work.") } },
                            retry = config.workRetry,
                        )
                    }
                }
                launch { reconcile(bridge, syncQueue) }
                launch(start = CoroutineStart.UNDISPATCHED) { followTerminal(bridge) }
                launch { keepalive(bridge, resumes) }
                try {
                    reader.await()
                } finally {
                    // A cancelled writer can still be blocked in SSH until the socket closes.
                    bridge.close()
                    coroutineContext.cancelChildren()
                    lost(bridge)
                }
            }
        } finally {
            // Unless a newer connection has taken their place.
            locked {
                if (syncs === queue) syncs = null
                if (current === bridge) {
                    current = null
                    resumeChecks = null
                }
            }
            bridge.close()
        }
    }

    private suspend fun watchOverview(
        bridge: BridgeSession,
        wanted: Flow<Boolean>,
        watch: Call,
        unwatch: Call,
        lettingGo: () -> Unit = {},
        refused: (RequestFailed) -> Unit = {},
        /** How long after a refusal to ask again while it is still wanted; null not to. */
        retry: Duration? = null,
    ) {
        var requested = false
        try {
            wanted.collectLatest { looking ->
                if (looking == requested) return@collectLatest
                // Whether it is wanted now supersedes a reply still in flight.
                // Unwatch is sent even if the original watch has not answered.
                requested = looking
                if (!looking) lettingGo()
                while (true) {
                    try {
                        bridge.call(if (looking) watch else unwatch)
                        break
                    } catch (e: RequestFailed) {
                        // The other subscriptions and conversation watches can continue.
                        if (looking) refused(e)
                        if (!looking || retry == null) break
                        delay(retry)
                    }
                }
            }
        } catch (_: ConnectionLost) {
            // The next connection starts with fresh subscriptions.
        }
    }

    /**
     * Watches the terminal the app asks for while it is in the foreground,
     * and lets it go in the background or when the app no longer asks. The
     * computer follows one terminal per connection, and a watch replaces the
     * last, so a new ask needs no unwatch first. A new ask supersedes a reply
     * still in flight.
     */
    private suspend fun followTerminal(bridge: BridgeSession) {
        var watching: TerminalWant? = null
        try {
            combine(terminalWanted, foreground) { wanted, looking -> wanted.takeIf { looking } }.collectLatest { wanted ->
                if (wanted == watching) return@collectLatest
                val previous = watching
                watching = wanted
                terminalLetGo()
                try {
                    when {
                        wanted != null -> bridge.call(Call.WatchTerminal(wanted.session))
                        // An ended watch is gone already.
                        previous != null && !terminalHasEnded(previous.session) -> bridge.call(Call.UnwatchTerminal(previous.session))
                    }
                } catch (e: RequestFailed) {
                    if (wanted != null) terminalEnded(wanted.session, e.message ?: "This terminal can't be followed.")
                }
            }
        } catch (_: ConnectionLost) {
            // The next connection watches it again.
        } finally {
            terminalLetGo()
        }
    }

    private fun terminalLetGo() = _state.update { state ->
        if (state.terminal?.followed == true) state.copy(terminal = state.terminal.copy(followed = false)) else state
    }

    /**
     * [session]'s terminal can't be followed any longer: it says [message]
     * beside its last screen, and isn't watched again until asked for.
     */
    private fun terminalEnded(session: String, message: String) {
        _state.update { state ->
            val held = state.terminal?.takeIf { it.session == session } ?: return@update state
            state.copy(terminal = held.copy(ended = message, followed = false))
        }
        terminalWanted.update { wanted -> wanted?.takeIf { it.session != session } }
    }

    private fun terminalHasEnded(session: String): Boolean =
        _state.value.terminal?.let { it.session == session && it.ended != null } == true

    /**
     * Reconciles the requested watch for each conversation. A new decision
     * for one conversation can supersede a reply that is still pending.
     */
    private suspend fun reconcile(bridge: BridgeSession, queue: Channel<Sync>) = coroutineScope {
        val watched = HashSet<String>()
        val replies = HashMap<String, Job>()
        // Asked for again in the background, to be watched on return.
        val deferred = HashSet<String>()
        for ((session, kind, settled) in queue) {
            // A recovery given up on, or closed, since it was queued.
            if (kind == SyncKind.Resync && locked { session !in resyncing }) continue
            val held = _state.value.conversations[session]
            val looking = foreground.value || locked { session in inFlight }
            val force = when {
                held == null -> {
                    deferred -= session
                    false
                }
                looking -> deferred.remove(session) || kind != SyncKind.Settle
                else -> {
                    if (kind != SyncKind.Settle) deferred += session
                    false
                }
            }
            // An ended conversation, whose updates stopped or can't be read, is
            // let go unless asked for again; in the background or closed, every
            // one is once its requests are answered, which need its watch.
            val wanted = when (held) {
                null -> (session in watched || kind == SyncKind.Watch) && locked { session in inFlight }
                else -> looking && (force || held.ended == null)
            }
            val call = when {
                wanted && (force || session !in watched) -> {
                    watched += session
                    // Only one just opened starts at its newest items.
                    Call.WatchConversation(session, returning = !locked { newlyOpened.remove(session) })
                }
                !wanted && watched.remove(session) -> {
                    // Let go, it no longer hears what changes there.
                    if (held != null) markStale(session)
                    Call.UnwatchConversation(session)
                }
                else -> null
            }
            if (call == null) {
                settled?.let { answered -> replies[session].let { reply -> launch { reply?.join(); answered.complete(Unit) } } }
                continue
            }
            replies.entries.removeAll { it.value.isCompleted }
            replies.remove(session)?.cancelAndJoin()
            replies[session] = launch(start = CoroutineStart.UNDISPATCHED) {
                try {
                    bridge.call(call)
                } catch (e: RequestFailed) {
                    ensureActive()
                    if (call is Call.WatchConversation) {
                        // An earlier watch may still stand if a replacement
                        // failed. Leave it eligible for an explicit unwatch.
                        locked { resyncing -= session }
                        markEnded(session, e.message ?: "This chat can't be followed.")
                    }
                } catch (_: ConnectionLost) {
                    // Every held conversation is watched again after reconnect.
                }
                settled?.complete(Unit)
            }
        }
    }

    private suspend fun keepalive(bridge: BridgeSession, resumes: ReceiveChannel<Unit>) {
        while (true) {
            // Also while files go in the background: a connection that hangs would hold them up.
            val checkingOnReturn = if (wanted()) {
                // Once the connection has been quiet a while, since what the
                // computer sends shows it is there; and once the phone itself
                // has said nothing for as long, since what it sends tells the
                // computer it still watches, so it doesn't wake the phone too.
                var resumed = false
                while (!resumed) {
                    val wait = config.pingInterval - maxOf(bridge.quietFor(), bridge.silentFor())
                    if (!wait.isPositive()) break
                    resumed = withTimeoutOrNull(wait) { resumes.receive() } != null
                }
                resumed
            } else {
                resumes.receive()
                true
            }
            if (wanted() && !ping(bridge, resumes, checkingOnReturn)) return
        }
    }

    private suspend fun ping(
        bridge: BridgeSession,
        resumes: ReceiveChannel<Unit>,
        checkingOnReturn: Boolean,
    ): Boolean = coroutineScope {
        val asked = timeSource.markNow()
        val written = MutableStateFlow<TimeMark?>(null)

        /**
         * How long ago the check left. Until it has, how long ago the last
         * bytes did of what it waits behind, such as a photo: while those
         * move, the connection is alive.
         */
        fun sinceSent(): Duration = (written.value ?: bridge.lastWritten)?.elapsedNow() ?: Duration.INFINITE

        /** How long nothing has moved since [since]. */
        fun quiet(since: TimeMark = asked) = minOf(since.elapsedNow(), bridge.quietFor(), sinceSent())

        /**
         * [limit], or the whole deadline where something slow to leave goes
         * ahead of the check: a slow link takes it in steps seconds apart.
         */
        fun patience(limit: Duration) = if (bridge.heldUp(config.pingTimeout)) config.pingTimeout else limit

        // Silence while the check waits says, before its deadline, that the
        // computer may be gone; anything heard meanwhile says it isn't.
        val silence = launch {
            while (true) {
                val wait = patience(config.unresponsiveAfter) - quiet()
                if (wait.isPositive()) {
                    answering(bridge)
                    delay(wait)
                } else {
                    unresponsive(bridge)
                    delay(UNRESPONSIVE_POLL)
                }
            }
        }
        // Time the reply independently so we can close the channel even if writing the ping stalls.
        val reply = async {
            try {
                bridge.ping { written.value = timeSource.markNow() }
                true
            } catch (_: RequestFailed) {
                true // Even a negative reply proves the connection works.
            } catch (_: ConnectionLost) {
                false
            }
        }
        val resumeTimeout = minOf(config.pingTimeout, 5.seconds)

        /**
         * The reply, or null once nothing at all has been heard for [limit]
         * since [since]: a reply queued behind a long update on a slow link
         * is still coming.
         */
        suspend fun replyWithin(limit: Duration, since: TimeMark = asked, wait: suspend () -> Boolean?): Boolean? {
            while (true) {
                // However busy the connection, an answer stuck behind it this
                // long is one that isn't coming: a fresh connection is.
                val latest = config.pingTimeout * PING_GIVE_UP - minOf(asked.elapsedNow(), sinceSent())
                val left = minOf(patience(limit) - quiet(since), latest)
                if (!left.isPositive()) return null
                withTimeoutOrNull(left) { wait() }?.let { return it }
            }
        }
        val answered = if (checkingOnReturn) {
            replyWithin(resumeTimeout) { reply.await() }
        } else {
            replyWithin(config.pingTimeout) {
                select<Boolean?> {
                    reply.onAwait { it }
                    // A ping already in flight doubles as the resume probe.
                    resumes.onReceive { replyWithin(resumeTimeout, timeSource.markNow()) { reply.await() } ?: false }
                }
            }
        }
        silence.cancel()
        if (answered != true) {
            bridge.close()
            reply.cancel()
        } else {
            answering(bridge)
        }
        answered == true
    }

    /** The connection [bridge] stopped answering for now: what is shown is as of the last it sent. */
    private fun unresponsive(bridge: BridgeSession) = _state.update { state ->
        if (current !== bridge || state.connection != ConnectionState.Connected) return@update state
        // Heard from since it was found quiet.
        if (bridge.quietFor() < config.unresponsiveAfter) return@update state
        state.copy(connection = ConnectionState.Unresponsive, lastHeard = lastHeardAfter(state, bridge))
    }

    /** The connection [bridge] answers again, having missed nothing: it was never lost. */
    private fun answering(bridge: BridgeSession) = _state.update { state ->
        if (current !== bridge || bridge.isClosed || state.connection != ConnectionState.Unresponsive) return@update state
        state.copy(connection = ConnectionState.Connected, lastHeard = state.lastHeard.takeUnless { state.caughtUp })
    }

    /**
     * The connection [bridge] ended. Until the next one is caught up, the
     * sessions and every conversation held are as of its last word.
     */
    private fun lost(bridge: BridgeSession) = _state.update { state ->
        val at = lastHeardAfter(state, bridge)
        state.copy(
            caughtUp = false,
            lastHeard = at,
            conversations = state.conversations.mapValues { (_, held) -> held.markedStale(at) },
        )
    }

    /** What [bridge] shows has stopped being current, while the connection itself goes on. */
    private fun outOfDate(bridge: BridgeSession) = _state.update { state ->
        // Current until now, when it stops hearing.
        if (bridge.isClosed || !state.caughtUp) state else state.copy(caughtUp = false, lastHeard = state.lastHeard ?: ages.markNow())
    }

    /** What [bridge] shows is current, as long as it is still the connection. */
    private fun caughtUp(bridge: BridgeSession, change: (RemoteState) -> RemoteState = { it }) = _state.update { state ->
        // Checked within the update: once lost() has run, this connection's word is out of date.
        if (bridge.isClosed) state else change(state).copy(caughtUp = true, lastHeard = null)
    }

    /** When what is shown dates from as [bridge] stops being live: now's last word, or an earlier one already out of date. */
    private fun lastHeardAfter(state: RemoteState, bridge: BridgeSession): TimeMark =
        if (state.live) bridge.heardAt else state.lastHeard ?: bridge.heardAt

    private fun markStale(session: String) = _state.update { state ->
        val held = state.conversations[session] ?: return@update state
        val marked = held.markedStale(lastCurrent())
        if (marked === held) state else state.copy(conversations = state.conversations + (session to marked))
    }

    /**
     * Out of date until watched again, unless it has ended: then there is
     * nothing more to hear, and the notice saying so is what it shows.
     */
    private fun Conversation.markedStale(since: TimeMark) = if (stale || ended != null) this else copy(staleSince = since)

    /** When a conversation that isn't stale was last current, as it stops being followed. */
    private fun lastCurrent(): TimeMark = current?.heardAt ?: ages.markNow()

    private fun markEnded(session: String, message: String) {
        _state.update { state ->
            val held = state.conversations[session] ?: return@update state
            state.copy(conversations = state.conversations + (session to held.copy(ended = message, staleSince = null)))
        }
    }

    private fun handle(bridge: BridgeSession, event: Event) {
        // Anything heard says the computer is there.
        answering(bridge)
        when (event) {
            // A list from the connection up now: what was out of date is caught up.
            // One still in flight as the list is let go brings it no more up to date.
            is Event.Sessions ->
                if (foreground.value) {
                    caughtUp(bridge) { it.copy(sessions = event.sessions, projects = event.projects) }
                } else {
                    _state.update { it.copy(sessions = event.sessions, projects = event.projects) }
                }
            is Event.Notifications -> _state.update { it.copy(notices = event.notices) }
            is Event.Computers -> _state.update { it.copy(computers = event.computers) }
            is Event.WorkUpdated -> _state.update { it.copy(work = event.work, workFailure = null) }
            is Event.Conversation -> {
                val update = event.update
                val session = update.session
                // Recovering: the updates in flight before the reset no longer line up.
                if (!update.reset && locked { session in resyncing }) return
                var desynced = false
                _state.update { state ->
                    val held = state.conversations[session] ?: return@update state
                    val applied = held.apply(update)
                    desynced = applied.desynced
                    if (desynced) return@update state
                    state.copy(conversations = state.conversations + (session to applied.conversation))
                }
                when {
                    desynced -> resync(session, "This chat keeps falling out of step.")
                    update.reset -> locked { resyncing -= session }
                    // Back in step: a later slip starts the count over.
                    else -> locked { recoveries -= session }
                }
            }
            is Event.Unreadable -> {
                val session = event.session
                if (session !in _state.value.conversations) return
                val recovering = locked { session in resyncing }
                when {
                    // Even a fresh reset can't be read: watching again won't help.
                    recovering && event.reset -> giveUp(session, UNREADABLE)
                    // From before the reset that is on its way.
                    recovering -> Unit
                    else -> resync(session, UNREADABLE)
                }
            }
            is Event.ConversationEnded -> markEnded(event.session, event.message)
            // A screen from a watch since replaced is no longer wanted.
            is Event.TerminalScreenUpdated -> _state.update { state ->
                val held = state.terminal?.takeIf { it.session == event.screen.session && it.ended == null } ?: return@update state
                state.copy(terminal = held.copy(screen = event.screen, followed = true))
            }
            is Event.TerminalWatchEnded -> terminalEnded(event.ending.session, event.ending.message)
            is Event.Closing, is Event.Unknown -> Unit
        }
    }

    /**
     * Watches [session] again for a fresh reset, unless that is already under
     * way, or gives up with [failure] once that has failed to help a few times in a row.
     */
    private fun resync(session: String, failure: String) {
        val start = locked {
            if (session in resyncing) return@locked null
            val count = (recoveries[session] ?: 0) + 1
            recoveries[session] = count
            if (count > MAX_RECOVERIES) return@locked false
            resyncing += session
            true
        } ?: return
        if (start) sync(session, SyncKind.Resync) else giveUp(session, failure)
    }

    private fun giveUp(session: String, message: String) {
        locked { resyncing -= session }
        markEnded(session, message)
        sync(session, SyncKind.Settle)
    }

    private companion object {
        /** [message] as a sentence to show, with a stand-in when there is none. */
        fun sentence(message: String?): String {
            val text = message?.trim().orEmpty().ifEmpty { return "The connection failed." }
            return if (text.last() in ".?!…") text else "$text."
        }

        const val MAX_RECOVERIES = 3

        /** How many conversations left are kept to show at once when opened again. */
        const val KEPT_CONVERSATIONS = 8

        /** How far apart two readings of the clocks may be and still say the same. */
        val CLOCKS_AGREE = 10.seconds

        /** How many keepalive deadlines an answer may take while the connection stays busy. */
        const val PING_GIVE_UP = 3

        /** How often a check that has gone unanswered looks for the computer being heard again. */
        val UNRESPONSIVE_POLL = 500.milliseconds
        const val UNREADABLE = "This app can't read part of this chat. Update the app."
    }

    private fun backoff(attempt: Int): Duration {
        val base = config.backoffStart * (1 shl (attempt - 1).coerceIn(0, 10))
        val capped = if (base > config.backoffMax) config.backoffMax else base
        // Up to a fifth either way, so several phones don't retry in step.
        val jitter = 0.8 + random.nextDouble() * 0.4
        return (capped.inWholeMilliseconds * jitter).toLong().milliseconds
    }

    private val lockObject = SynchronizedObject()
    private inline fun <T> locked(block: () -> T): T = synchronized(lockObject, block)
}
