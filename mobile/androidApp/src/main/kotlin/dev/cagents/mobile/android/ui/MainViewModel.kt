package dev.cagents.mobile.android.ui

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.ComputerLink
import dev.cagents.mobile.android.Shared
import dev.cagents.mobile.android.data.CollapsedGroups
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.DismissedProblems
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.KeptMoves
import dev.cagents.mobile.android.data.PreferencesSetStore
import dev.cagents.mobile.android.data.PreferencesTextStore
import dev.cagents.mobile.android.data.SeenAlerts
import dev.cagents.mobile.android.data.SeenNotices
import dev.cagents.mobile.android.data.SettledRequests
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.push.PushRegistrar
import dev.cagents.mobile.client.AccountsReading
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.AnswerTurns
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.LastStart
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.client.DefaultChoice
import dev.cagents.mobile.client.HistorySearch
import dev.cagents.mobile.client.LimitWaits
import dev.cagents.mobile.client.LocalClock
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.SessionMoves
import dev.cagents.mobile.client.SettledRequest
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.Started
import dev.cagents.mobile.client.StepProblem
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.client.WorkStep
import dev.cagents.mobile.client.answerFailure
import dev.cagents.mobile.client.atWork
import dev.cagents.mobile.client.defaultMade
import dev.cagents.mobile.client.describe
import dev.cagents.mobile.client.mayHaveBeenDone
import dev.cagents.mobile.client.pairAgainToStartWork
import dev.cagents.mobile.client.placeOf
import dev.cagents.mobile.client.undone
import dev.cagents.mobile.client.unknownOpHint
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.TerminalHistory
import dev.cagents.mobile.protocol.Work
import java.util.UUID
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.launchIn
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.flow.onEach
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.transformLatest
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

/** What the screens show and do of one computer, [on]'s, and never another. */
class MainViewModel(app: Application, private val on: ComputerLink) : AndroidViewModel(app) {
    private val graph = app.graph
    private val controller = on.controller

    /** Which computer it is; see [ConnectionSettings.computerId]. */
    val id: String get() = on.id

    val remote: StateFlow<RemoteState> = controller.state

    /** Notifications: whether the computer offers them, and their state. */
    val push: PushRegistrar = on.push
    val settings: StateFlow<ConnectionSettings> = on.settings

    /** What to call the computer, told apart from any other of the same name. */
    val name: StateFlow<String> = graph.settings.computers.map { it.names[id] }.filterNotNull().distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, graph.settings.computers.value.names[id] ?: on.name)

    /** [name] while the phone has other computers too, for screens to say which this is; null when there is no other to mistake it for. */
    val among: StateFlow<String?> = combine(name, graph.settings.computers) { name, computers -> name.takeIf { computers.all.size > 1 } }
        .stateIn(viewModelScope, SharingStarted.Eagerly, name.value.takeIf { graph.settings.computers.value.all.size > 1 })

    /** [tree], and the problems the person cleared in Attention, which its marks leave out. */
    internal data class Agents(val tree: AgentsTree, val computerChanges: Int, val dismissed: Set<String>)

    /** What [Agents] is made from. */
    private data class Listed(val sessions: List<Session>?, val projects: List<Project>?, val computerChanges: Int)

    private val agentsPrefs = PreferencesSetStore(app.getSharedPreferences("agents", android.content.Context.MODE_PRIVATE))
    private val attentionPrefs = graph.attentionPrefs

    // Each keeps the set of the computer whose sessions show, which can lag
    // the settings while a switch closes the old connection.
    private val collapsedGroups = CollapsedGroups(agentsPrefs, settings.value.computer, remote.value.computerChanges)
    private val seenNotices = SeenNotices(attentionPrefs, settings.value.computer, remote.value.computerChanges)
    private val seenAlerts = SeenAlerts(attentionPrefs, settings.value.computer, remote.value.computerChanges)
    private val dismissedProblems = DismissedProblems(attentionPrefs, settings.value.computer, remote.value.computerChanges)

    /** The sessions as the computer's sidebar arranges them; null until the first list arrives. */
    internal val agents: StateFlow<Agents?> = remote
        .map { Listed(it.sessions, it.projects, it.computerChanges) }
        .distinctUntilChanged()
        .map { listed -> listed.sessions?.let { AgentsTree.of(it, listed.projects) to listed } }
        .combine(dismissedProblems.values) { arranged, dismissed ->
            arranged?.let { (tree, listed) -> Agents(tree, listed.computerChanges, dismissed) }
        }
        .flowOn(Dispatchers.Default)
        .stateIn(viewModelScope, SharingStarted.Eagerly, null)

    private val keptMoves = KeptMoves(PreferencesTextStore(app.getSharedPreferences("moves", android.content.Context.MODE_PRIVATE)))
    private val _moved = MutableStateFlow(keptMoves.of(settings.value.computer).moved)

    /** Sessions that went on under another id, also before the app last ended, oldest first: from the old one to the new. */
    internal val moved: StateFlow<Map<String, String>> = _moved.asStateFlow()

    /** What writes the draft of each conversation open now, by session. */
    internal val openDrafts = mutableListOf<Pair<String, () -> Unit>>()

    /** What is being sent to each conversation, outliving its screens. Made before moves are followed, which it follows too. */
    internal val outgoing = OutgoingMessages()

    /** What is being written to each conversation, one for all the screens that show it. */
    internal val chatDrafts = OpenChatDrafts(viewModelScope) { computer, session, scope -> ChatDraft(outgoing, graph.drafts, computer, session, scope) }

    /** What was typed towards questions that were gone before it was sent. */
    internal val leftAnswers = LeftAnswers(viewModelScope, chatDrafts, { settings.value.computer }, ::now) { _messages.trySend(ShortMessage(it)) }

    /** The messages that weren't sent or may not have been, also from before the app last ended. */
    internal val unconfirmed = UnconfirmedMessages(
        graph.sends,
        graph.drafts,
        say = { _messages.trySend(ShortMessage(it)) },
        takenOff = outgoing::arrived,
    )

    /** The id [session] goes by now; null when it hasn't changed. */
    internal fun wentTo(session: String): String? = generateSequence(moved.value[session]) { moved.value[it] }.lastOrNull()

    /** The id [session] goes by now, changed or not. */
    internal fun now(session: String): String = wentTo(session) ?: session

    /** [session]'s conversation as it is now, if it is followed. */
    internal fun conversation(session: String): Conversation? = remote.value.conversations[now(session)]

    /** Follows sessions to their new ids, each with the draft written to it. */
    private suspend fun followMoves() {
        var computer = remote.value.computerChanges
        var moves = SessionMoves(keptMoves.of(settings.value.computer))
        // A screen shown again after the app restarted may still be of the old one.
        fun known() {
            _moved.value = moves.kept.moved
            _moved.value.forEach { (from, to) -> outgoing.moved(from, to) }
        }
        known()
        remote.map { it.sessions to it.computerChanges }.distinctUntilChanged().collect { (sessions, changes) ->
            if (changes != computer) {
                computer = changes
                moves = SessionMoves(keptMoves.of(settings.value.computer))
                known()
            }
            val before = moves.kept
            val gone = moves.follow(sessions ?: return@collect)
            gone.forEach { (from, to) ->
                // What was typed a moment ago goes along.
                openDrafts.filter { it.first == from }.forEach { (_, keep) -> keep() }
                drafts.move(settings.value.computer, from, to)
                outgoing.moved(from, to)
                unconfirmed.moved(from, to)
                leftAnswers.moved(from, to)
            }
            if (moves.kept != before) keptMoves.keep(settings.value.computer, moves.kept)
            _moved.value = moves.kept.moved
        }
    }

    private val settledRequests = SettledRequests(
        PreferencesTextStore(app.getSharedPreferences("settled", android.content.Context.MODE_PRIVATE)),
        settings.value.computer,
        remote.value.computerChanges,
    )

    /** The requests this phone answered on the computer that shows, which transcripts keep showing. */
    val settled: StateFlow<List<SettledRequest>> = settledRequests.values

    /** What [inbox] was made from: whether the computer had listed its sessions, and how many times the computer had changed. */
    internal class Attention(val inbox: AttentionInbox, val loaded: Boolean, val computerChanges: Int)

    internal val attention: StateFlow<Attention> = remote
        .map { Triple(it.sessions, it.notices, it.computerChanges) }
        .distinctUntilChanged()
        .combine(dismissedProblems.values) { (sessions, notices, changes), dismissed ->
            Attention(AttentionInbox.of(sessions.orEmpty(), notices, dismissed), loaded = sessions != null, changes)
        }
        .flowOn(Dispatchers.Default)
        .stateIn(viewModelScope, SharingStarted.Eagerly, Attention(AttentionInbox(emptyList(), emptyList(), emptyList()), false, remote.value.computerChanges))

    /** What needs the person, for Attention and its badge. */
    val inbox: StateFlow<AttentionInbox> = attention
        .map { it.inbox }
        .stateIn(viewModelScope, SharingStarted.Eagerly, attention.value.inbox)

    /**
     * Whether the computer can't be reached for now, as Attention sorts it:
     * once that has gone on for a moment, so a short drop moves nothing.
     */
    @OptIn(ExperimentalCoroutinesApi::class)
    private val away: Flow<Boolean> = remote
        .map { it.connection.failing }
        .distinctUntilChanged()
        .transformLatest { failing ->
            if (failing) delay(AWAY_AFTER)
            emit(failing)
        }

    /** What Attention and the list of computers say of it. */
    internal val standing: StateFlow<Standing> by lazy {
        val working = remote.map { state -> state.sessions.orEmpty().count { it.atWork } }.distinctUntilChanged()
        combine(name, link, away, attention, combine(working, attentionUnseen, ::Pair)) { name, link, away, attention, (working, unseen) ->
            Standing(id, name, link, away, attention, working, unseen)
        }.stateIn(viewModelScope, SharingStarted.Eagerly, Standing(id, name.value, link.value, false, attention.value, 0, false))
    }

    /** The projects and channels collapsed in Projects. */
    val collapsed: StateFlow<Set<String>> = collapsedGroups.collapsed

    fun toggleCollapsed(group: String) = collapsedGroups.toggle(group, remote.value.computerChanges)

    /** Whether Attention has anything waiting or new since the person last looked. */
    val attentionUnseen: StateFlow<Boolean> = combine(inbox, seenNotices.values) { inbox, seen -> inbox.unseen(seen) }
        .distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, false)

    /** The person is looking at Attention's list as it shows now: its news is seen. */
    fun attentionSeen() {
        val shown = attention.value
        // Not before the computer said what there is, nor with nothing
        // showing: the notices may not have arrived yet, and the set would
        // forget what was seen. Only what shows, so the set doesn't grow
        // with cleared notices; an ID once cleared doesn't come back.
        if (shown.loaded && shown.inbox.news.isNotEmpty()) seenNotices.set(shown.inbox.news, shown.computerChanges)
    }

    /** An alert whose row or card was visible in the foreground. */
    internal fun alertSeen(key: String, changes: Int) {
        val state = remote.value
        if (changes != state.computerChanges) return
        seenAlerts.update(changes) { seen ->
            if (key in seen) return@update seen
            // Prune in batches from the latest live data, keeping pending
            // alerts even when the person has since scrolled them off screen.
            val retained = if (seen.size >= 128 && state.live) {
                val pending = state.sessions.orEmpty().mapNotNullTo(HashSet(), AgentAlerts::seenKey)
                state.notices.mapTo(pending) { AgentAlerts.seenNoticeKey(it.id) }
                // A card that adds messages to a request is seen as both.
                AttentionInbox.of(state.sessions.orEmpty(), state.notices).needsYou.mapNotNullTo(pending, AgentAlerts::seenKey)
                seen intersect pending
            } else seen
            retained + key
        }
    }

    /**
     * Clears [entries], as each card's Clear would: acknowledges their
     * notices on the computer, a few at a time, and dismisses here the
     * problems their sessions still report. Says once what couldn't be
     * cleared.
     */
    fun clear(entries: List<AttentionEntry>) {
        // Only what still shows, and as of the computer it shows from: a
        // card of the last computer's, tapped as a switch lands, clears
        // nothing of the new one's.
        val shown = attention.value
        val showing = shown.inbox.run { needsYou + failed + finished }.mapTo(HashSet()) { it.key }
        val clearing = entries.filter { it.clearable && it.key in showing }
        if (clearing.isEmpty()) return
        val changes = shown.computerChanges
        val problems = clearing.mapNotNullTo(HashSet()) { it.problem }
        if (problems.isNotEmpty()) dismissedProblems.update(changes) { it + problems }
        val notices = clearing.flatMap { it.notices }.distinct()
        if (notices.isEmpty()) return
        viewModelScope.launch {
            val acknowledging = Semaphore(ACKNOWLEDGING_AT_ONCE)
            // Those the computer may have cleared are gone from its list once it is back, or still there to clear.
            var unsure = 0
            val failures = notices
                .map { notice ->
                    async {
                        acknowledging.withPermit {
                            failureOf({ e -> if (mayHaveBeenDone(e)) "".also { unsure++ } else explain(e) }) { controller.acknowledge(notice) }
                        }
                    }
                }
                .awaitAll()
                .mapNotNull { it?.ifEmpty { null } }
            if (failures.isEmpty()) {
                if (unsure > 0) _messages.send(ShortMessage("The answer was lost. What wasn’t cleared shows here once the computer is back."))
                return@launch
            }
            val why = failures.first()
            _messages.send(ShortMessage(if (notices.size == 1) why else "Couldn't clear ${failures.size} of ${notices.size}. $why"))
        }
    }

    init {
        // However the computer changes, by hand or by pairing, its own
        // groups and Attention show once its sessions do.
        remote
            .map { it.computerChanges }
            .distinctUntilChanged()
            .onEach { changes ->
                val computer = settings.value.computer
                collapsedGroups.load(computer, changes)
                seenNotices.load(computer, changes)
                seenAlerts.load(computer, changes)
                dismissedProblems.load(computer, changes)
                settledRequests.load(computer, changes)
                unconfirmed.load(computer)
            }
            .launchIn(viewModelScope)
        // After those, as what moved meanwhile takes its messages along.
        viewModelScope.launch { followMoves() }
        // Asked on each connection, until none is left that the computer can say of.
        remote
            .map { it.live && it.supports(Feature.MessageKeys) }
            .combine(unconfirmed.left.map { left -> left.any { it.askable } }) { reachable, asking -> reachable && asking }
            .distinctUntilChanged()
            .onEach { if (it) unconfirmed.resolve(controller::messageOutcome) }
            .launchIn(viewModelScope)
        // A dismissed problem is forgotten once its session no longer
        // reports it, or works again, so the same one coming back later shows.
        remote
            .map { state -> state.sessions to state.computerChanges }
            .distinctUntilChanged()
            .flowOn(Dispatchers.Default)
            .onEach { (sessions, changes) ->
                if (sessions != null) dismissedProblems.update(changes) { AttentionInbox.stillDismissed(it, sessions) }
            }
            .launchIn(viewModelScope)
    }

    /**
     * What a destination's frame shows of the connection. It leaves out the
     * conversations, so their streaming doesn't redraw a list beside them.
     */
    val link: StateFlow<Link> = remote
        .map(::Link)
        .distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, Link(remote.value))

    /** The fingerprint trusted at each of the configured computer's addresses that has one, in their order. */
    val pinnedFingerprints: StateFlow<Map<String, String>> = combine(settings, graph.hostKeys.revision) { settings, _ ->
        settings.hosts.mapNotNull { host -> graph.hostKeys.pinned(settings.hostKeyId(host))?.let { host to it } }.toMap()
    }.stateIn(viewModelScope, SharingStarted.Eagerly, emptyMap())

    /** Shows [message] briefly, as for a control the computer can't serve yet, with a way to open the web page at [link]. */
    fun tell(message: String, link: String? = null) {
        _messages.trySend(ShortMessage(message, link))
    }

    private val _messages = Channel<ShortMessage>(Channel.BUFFERED)
    /** Short messages for a snackbar, such as why an action failed. */
    val messages = _messages.receiveAsFlow()

    /** How many messages to its agents this phone keeps that weren't sent. */
    suspend fun unsent(): Int = graph.drafts.count(settings.value.computer)

    fun trustHostKey(failure: ConnectFailure.UnknownHostKey) {
        val before = settings.value
        val twin = graph.settings.computers.value.twin(before, failure.keyType, failure.fingerprint)
        if (twin != null && before.hostKeys.isNotEmpty()) {
            dismissHostKey(failure.fingerprint)
            tell("That is ${graph.settings.computers.value.names[twin.computerId]}, which this phone already has. Nothing was changed.")
            return
        }
        graph.computers.update { computers ->
            computers.trusting(before.key, failure.keyType, failure.fingerprint).also { now ->
                // Before anything can connect to it.
                val trusted = twin?.let { now.byKey(it.key) } ?: now.byKey(before.key) ?: now.all.first { it !in computers.all }
                graph.hostKeys.pin(listOf(trusted.hostKeyId(failure.host.ifEmpty { before.host })), failure.fingerprint, failure.keyType)
            }
        }
        // Known by another key, it is another computer now, which connects by itself.
        if (graph.computers.byKey(before.key) != null) controller.retryNow()
    }

    /**
     * Forgets the trusted host key at [host], or at every address when null,
     * so the next connection there asks again.
     */
    fun forgetHostKey(host: String? = null) {
        val settings = settings.value
        graph.hostKeys.forget(host?.let { listOf(settings.hostKeyId(it)) } ?: settings.hostKeyIds)
        controller.retryNow()
    }

    private val _dismissedHostKey = MutableStateFlow<String?>(null)
    /** The host key fingerprint whose trust prompt the person put off. */
    val dismissedHostKey: StateFlow<String?> = _dismissedHostKey.asStateFlow()

    fun dismissHostKey(fingerprint: String) {
        _dismissedHostKey.value = fingerprint
    }

    fun reviewHostKey() {
        _dismissedHostKey.value = null
    }

    fun retryNow() = controller.retryNow()

    /** Changes as other apps' words and files are put in a message; see [takeShared]. */
    internal val sharedGiven: StateFlow<Any> = graph.sharedIn.given

    /** What another app shared for the message to [session], once. */
    internal fun takeShared(session: String): List<Shared> = graph.sharedIn.take(id, session)

    /** [shared] didn't get into the message to [session], and waits for it to show again. */
    internal fun keepShared(session: String, shared: Shared) = graph.sharedIn.give(shared, id, session)

    /** The New chat sheet, or null for a chat, that shows what another app shared, as it opens. */
    internal val sharedOpened: SharedFlow<String?> = graph.sharedIn.opened

    /** How many screens show each conversation: the same one can be open from Projects and from Attention. */
    private val openScreens = mutableMapOf<String, Int>()

    fun openConversation(session: String) {
        openScreens[session] = (openScreens[session] ?: 0) + 1
        controller.open(session)
    }

    /** The person is looking at [session]: its notification has done its job. */
    fun sawSession(session: String) {
        val computer = settings.value.computerId
        graph.scope.launch { graph.agentNotifications.opened(computer, session) }
    }

    /** Stops following [session] once no screen shows it. */
    fun closeConversation(session: String) {
        val left = (openScreens[session] ?: 1) - 1
        if (left > 0) {
            openScreens[session] = left
            return
        }
        openScreens -= session
        controller.close(session)
    }
    /** Follows [session]'s terminal screen, in place of any other; see [dev.cagents.mobile.client.RemoteController.watchTerminal]. */
    fun watchTerminal(session: String) = controller.watchTerminal(session)

    /** Stops following [session]'s terminal, unless another has taken its place. */
    fun unwatchTerminal(session: String) = controller.unwatchTerminal(session)

    /**
     * Reads the newest rows of the terminal followed or those [above] a page
     * read before. One of [read] and [refused] hears of it: with why, and
     * whether those rows are gone from the terminal for good.
     */
    fun readTerminalHistory(session: String, above: String?, read: (TerminalHistory) -> Unit, refused: (String, gone: Boolean) -> Unit) {
        viewModelScope.launch {
            var gone = false
            failureOf({ e ->
                gone = e is RequestFailed && e.code == ErrorCode.NotFound
                explain(e)
            }) { read(controller.readTerminalHistory(session, above)) }?.let { refused(it, gone) }
        }
    }

    /** The computer's work in progress as last listed, and why it can't be, when it said so. */
    internal data class InProgress(val work: Work?, val failure: String?)

    /** Kept current while a screen follows it; see [watchWork]. */
    internal val work: StateFlow<InProgress> = remote
        .map { InProgress(it.work, it.workFailure) }
        .distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, InProgress(remote.value.work, remote.value.workFailure))

    /** Follows the computer's work in progress until [unwatchWork], for one screen. */
    fun watchWork() = controller.watchWork()
    fun unwatchWork() = controller.unwatchWork()

    suspend fun pullRequest(item: String) = controller.pullRequest(item)
    suspend fun workChanges(item: String, range: String?) = controller.workChanges(item, range)
    suspend fun workFile(request: Call.ReadWorkFile) = controller.workFile(request)
    suspend fun workNext(item: String) = controller.workNext(item)
    suspend fun takeStep(step: Call) = controller.takeStep(step)

    private val stewards = mutableMapOf<String, WorkStewarding>()

    /** How [item] stands in the steward queue, the same for every page that shows it: a change to that outlives the page it was asked on. */
    internal fun steward(item: String) = stewards.getOrPut(item) {
        WorkStewarding(item, viewModelScope, controller::stewarding, ::stewardFailure, ::tell)
    }

    /** Why the steward queue wasn't changed, or may not have been. */
    private fun stewardFailure(e: Exception): String =
        if (mayHaveBeenDone(e) && e is ConnectionLost) "The answer was lost, so the steward queue may have changed." else explain(e)

    /** Why a step with a branch wasn't taken, or may not have been, for the person. */
    internal fun stepFailure(step: WorkStep, e: Exception): StepProblem {
        val lost = mayHaveBeenDone(e)
        return StepProblem(step, if (lost && e is ConnectionLost) "The answer was lost, so it may have been done." else explain(e), lost)
    }

    private val merges = mutableMapOf<String, PullRequestMerge>()

    /** Merging the pull request of [item], the same for every page that shows it. */
    internal fun merge(item: String) = merges.getOrPut(item) {
        PullRequestMerge(item, viewModelScope, remote.map { it.live }, controller::takeStep, { controller.mergeQuestion(item, it) }, ::explain, ::tell)
    }

    private val workPrefs = app.getSharedPreferences("work", android.content.Context.MODE_PRIVATE)
    private val _sectionsOpen = MutableStateFlow(workPrefs.getBoolean("sections_open", false))

    /** Whether the person has descriptions open with every section, rather than folded to its first sentence. */
    val sectionsOpen: StateFlow<Boolean> = _sectionsOpen.asStateFlow()

    fun openSections(open: Boolean) {
        _sectionsOpen.value = open
        workPrefs.edit().putBoolean("sections_open", open).apply()
    }

    suspend fun refreshConversationForRead(session: String) = controller.refreshConversationForRead(session)
    suspend fun readConversation(session: String, checkpoint: String) =
        controller.readConversation(session, checkpoint)
    fun rewatch(session: String) = controller.rewatch(session)

    /**
     * Sends [draft], written to [session] on [computer]; [done] says how that
     * ended. Its files go to the computer first, which [progress] follows; see
     * [RemoteController.sendFiles]. One that may have been sent before goes
     * again only once the person chose that, under [again], its key then.
     */
    internal fun send(
        computer: String,
        session: String,
        draft: Draft,
        mode: SendMode,
        again: String?,
        progress: (Float?) -> Unit,
        done: (Sending) -> Unit,
    ) = viewModelScope.launch {
        var key: String? = null
        try {
            when (val before = unconfirmed.before(computer, now(session), draft, again, controller::messageOutcome)) {
                Before.Clear -> {}
                // Off the draft already: what was written after it, if anything, is still to send.
                Before.Arrived -> return@launch done(Sending.Failed)
                is Before.Doubt -> return@launch done(Sending.Doubted(before.key))
            }
            val text = draft.text.trim()
            val chat = remote.value.sessions?.firstOrNull { it.id == session }?.let(::sessionTitle) ?: "Chat"
            // Under no key until its agent is back: a message that never left can't have arrived.
            goingOnIn(session) { to ->
                val sent = unconfirmed.begin(computer, now(to), chat, draft)
                key = sent
                val goes: suspend (String?) -> Unit = { service -> unconfirmed.goes(sent, service) }
                if (draft.files.isEmpty()) {
                    controller.send(to, text, mode, draft.images, sent, goes)
                } else {
                    controller.sendFiles(to, text, mode, draft.images, draft.files.map(drafts::outgoing), progress, sent, goes)
                }
            }
        } catch (e: CancellationException) {
            // The app is closing, unless the person stopped it: next time it says so.
            done(Sending.Failed)
            throw e
        } catch (e: Exception) {
            val maybe = key?.let { unconfirmed.mayHaveArrived(it, e) } ?: false
            // Put away, the person is told once they are back; see [UnsentMessageDialog].
            val looking = graph.inForeground
            // The chat's own note says it where that shows.
            val noted = looking && unconfirmed.noteIn == now(session)
            key?.let { if (maybe) unconfirmed.lost(it, told = looking, noted) else unconfirmed.ended(it) }
            done(Sending.Failed)
            when {
                maybe && (!looking || noted) -> {}
                maybe -> _messages.send(ShortMessage("Your message may have been sent: the computer didn’t confirm it. Check the chat before sending it again."))
                draft.files.isNotEmpty() && e is RequestFailed && wentTo(session) != null ->
                    _messages.send(ShortMessage("The chat moved while your files were on their way, so your message wasn’t sent. Send it again."))
                else -> _messages.send(ShortMessage(explain(e)))
            }
            return@launch
        }
        val message = outgoing.going(session)
        done(Sending.Delivered)
        // Only once the draft is gone from the phone: one that came back without this would go twice.
        withContext(NonCancellable) {
            drafts.written()
            key?.let(unconfirmed::ended)
        }
        if (message != null) {
            untilShown(
                remote.map { state ->
                    state.conversations[now(session)]?.takeIf { state.live && it.loaded && !it.stale && it.ended == null }
                        ?.let { message !in outgoing.unshown(session, it) }
                },
            )
            outgoing.shown(session, message, conversation(session))
        }
    }

    /**
     * Runs [block] with the session that takes [session]'s messages: itself,
     * or, once its agent has ended, the one it goes on in after the computer
     * brought it back. That starts an agent, so only sending asks for it.
     */
    private suspend fun <T> goingOnIn(session: String, block: suspend (String) -> T): T {
        val held = conversation(session)
        return if (held?.state?.exited == true && held.state.readOnly == null) broughtBack(now(session), block) else block(session)
    }

    private suspend fun <T> broughtBack(session: String, block: suspend (String) -> T): T =
        controller.broughtBack(session, STARTING_WAIT, follow = ::openConversation, leave = ::closeConversation, block)

    /** Stops the message to [session] while its files are still on their way; it goes back to the message box. */
    fun stopSending(session: String) {
        if (outgoing.cancel(session)) unconfirmed.stopped(now(session))
    }

    /** Forgets a message that wasn't sent, or may not have been, with its draft. */
    fun discardUnsent(key: String) {
        viewModelScope.launch { unconfirmed.discard(key) }
    }

    /** Where drafts are kept: for each conversation of each computer, in order, outliving screens. */
    val drafts get() = graph.drafts

    suspend fun readDetail(request: Call.ReadDetail) = controller.readDetail(request)

    /** Held while an image of a transcript is on its way from the computer. */
    internal val readingImage = Mutex()

    fun interrupt(session: String) = change { controller.interrupt(session) }

    fun removeQueued(session: String, id: String) = change { controller.removeQueued(session, id) }
    fun sendQueuedNow(session: String) = change { controller.sendQueuedNow(session) }
    fun setModel(session: String, model: String, reasoning: String?) = change { controller.setModel(session, model, reasoning) }
    fun setPermissionMode(session: String, mode: String) = change { controller.setPermissionMode(session, mode) }
    fun setFastMode(session: String, enabled: Boolean) = change { controller.setFastMode(session, enabled) }
    fun compact(session: String) = change { controller.compact(session) }

    /** Changes a watched conversation, which shows how it stands as soon as the computer is back. */
    private fun change(block: suspend () -> Unit) = act(explain = ::explainChange, block = block)

    fun loadEarlier(session: String) = act { controller.loadEarlier(session) }
    fun showLatest(session: String) = act { controller.showLatest(session) }

    /** As [showLatest], for someone who didn't ask, so a failure isn't said either. */
    fun followLatest(session: String) = viewModelScope.launch { failureOf { controller.showLatest(session, following = true) } }

    /**
     * Answers a request; [done] says whether the computer took it. Once it
     * has, [settled] is kept for the transcript, as long as the computer
     * that shows is still the one it was answered on. The conversation is
     * followed until then, though the person may leave it meanwhile: the
     * computer drops an answer whose conversation is let go.
     */
    fun answer(
        session: String,
        request: String,
        action: String,
        answers: List<FieldAnswer>,
        note: String = "",
        settled: SettledRequest? = null,
        done: (AnswerEnd) -> Unit,
    ) {
        var inDoubt = false
        val changes = remote.value.computerChanges
        openConversation(session)
        act(
            onSuccess = {
                closeConversation(session)
                settled?.let { settledRequests.add(it, changes) }
                done(AnswerEnd.Taken)
            },
            onFailure = {
                closeConversation(session)
                done(if (inDoubt) AnswerEnd.InDoubt else AnswerEnd.NotTaken)
            },
            explain = {
                inDoubt = mayHaveBeenDone(it)
                answerFailure(it, computer())
            },
        ) { controller.answer(session, request, action, answers, note) }
    }

    private val _answering = MutableStateFlow<Map<Answering, String>>(emptyMap())

    /** The answers given from Attention that are under way: the label of each. */
    internal val answering: StateFlow<Map<Answering, String>> = _answering.asStateFlow()

    /** The computer takes one answer from a list at a time, so one tapped meanwhile waits its turn. */
    private val answerTurns = AnswerTurns()

    /**
     * Gives [answer] to the request [entry] leads with, once: its card waits
     * until the computer takes the request away, or says why it didn't take
     * the answer.
     */
    internal fun answer(entry: AttentionEntry, answer: QuickAnswer) {
        val session = entry.session?.id ?: return
        val request = entry.request ?: return
        val key = Answering.of(entry) ?: return
        fun waits(shown: Attention) = shown.inbox.needsYou.any { Answering.of(it) == key }
        // As of the computer it shows from: a card of the last computer's,
        // tapped as a switch lands, answers nothing.
        if (!waits(attention.value)) return
        var claimed = false
        _answering.update { under ->
            claimed = key !in under
            if (claimed) under + (key to answer.label) else under
        }
        if (!claimed) return
        viewModelScope.launch {
            try {
                // One answered elsewhere, or the last computer's, while this waited its turn asks nothing any more.
                val given = answerTurns.take { if (waits(attention.value)) controller.answer(session, request, answer) }
                if (!given) return@launch
                // The list follows; a card still there after that can be answered again.
                withTimeoutOrNull(ANSWER_SETTLES) { attention.first { shown -> !waits(shown) } }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                _messages.send(ShortMessage(answerFailure(e, computer())))
            } finally {
                _answering.update { it - key }
            }
        }
    }

    /** The New chat sheets' runs, kept across rotation; what their starts hold also outlives the app. */
    private val newWork = NewWorkRuns(
        graph.starts,
    ) { target, kept, finished, keep ->
        NewWorkRun(
            sheet = target.sheet,
            keeper = DraftKeeper(drafts, settings.value.computer, target.draft, viewModelScope),
            drafts = drafts,
            scope = viewModelScope,
            starter = WorkStarter(controller, { UUID.randomUUID().toString() }, kept?.memory ?: StartMemory()),
            restoredError = kept?.error,
            finished = finished,
            options = StartOptions(viewModelScope, controller::workOptions, ::optionsFailure),
            commands = StartCommands(viewModelScope, controller::workCommands),
            describe = { failure -> failure.describe(computer(), withheld = remote.value.withholds(Feature.StartWork)) },
            onStarted = ::followStart,
            keep = keep,
            onUsed = { agent, offered -> startedWith.write(settings.value.computerId, lastStart().then(agent, offered).encode()) },
            about = target.about,
        )
    }

    /** What [target]'s sheet has loaded and started; see [NewWorkRuns.open]. */
    internal fun newWork(target: NewWorkTarget): NewWorkRun = newWork.open(target, settings.value.computerId)

    internal fun closeNewWork(sheet: String) = newWork.close(sheet)

    /** The project a chat was last started in from this phone, by computer. */
    private val startedIn = PreferencesTextStore(app.getSharedPreferences("started-in", android.content.Context.MODE_PRIVATE))

    /**
     * Where a chat not asked for in any one project starts: the project the
     * phone last started one in, unless it was closed since. Null before
     * that; see [AppViewModel.projectToBeginIn].
     */
    internal fun projectToStartIn(): String? =
        startedIn.read(settings.value.computerId)?.takeIf { last -> remote.value.projects.orEmpty().any { it.id == last } }

    /** A chat was started in [project]; see [projectToStartIn]. */
    internal fun startedIn(project: String) = startedIn.write(settings.value.computerId, project)

    /** The agent and model a chat was last started with from this phone, by computer. */
    private val startedWith = PreferencesTextStore(app.getSharedPreferences("started-with", android.content.Context.MODE_PRIVATE))

    /** What the next chat there starts as, unless the person chooses otherwise. */
    internal fun lastStart(): LastStart = startedWith.read(settings.value.computerId)?.let(LastStart::decode) ?: LastStart()

    private val _starting = MutableStateFlow<Map<String, PendingStart>>(emptyMap())

    /** Agents started from the phone that the computer hasn't listed yet, or whose tab hasn't shown, by channel. */
    internal val starting: StateFlow<Map<String, PendingStart>> = _starting.asStateFlow()

    /**
     * Follows [started] until the computer lists its session, for its
     * channel to show it starting and then open on its tab. Unlisted after
     * [STARTING_WAIT], it is late: the channel stops showing it starting and
     * says it hasn't shown up, so it isn't started again unknowingly, and
     * still opens on it if it does. Once listed, it is let go after as long
     * again, whether or not its channel was open to show it.
     */
    private fun followStart(started: Started, label: String) {
        val pending = PendingStart(started.channel, started.agent, started.session, label)
        fun change(to: (PendingStart) -> PendingStart?) = _starting.update { all ->
            val now = all[started.channel]?.takeIf { it.agent == pending.agent } ?: return@update all
            to(now)?.let { all + (started.channel to it) } ?: (all - started.channel)
        }
        _starting.update { it + (started.channel to pending) }
        viewModelScope.launch {
            val listing = remote.mapNotNull { state -> state.sessions?.firstOrNull { pending.isOf(it) }?.id }
            val listed = withTimeoutOrNull(STARTING_WAIT) { listing.first() } ?: run {
                change { it.copy(late = true) }
                listing.first()
            }
            change { it.copy(listed = listed) }
            delay(STARTING_WAIT)
            change { null }
        }
    }

    /** [channel] has shown its started agent's tab. */
    internal fun startShown(channel: String) = _starting.update { it - channel }

    /**
     * The searches of the conversations one computer keeps. Its newest and
     * what matches a search can show side by side, so each is read on its own.
     */
    private class HistorySearches(val computerChanges: Int, val newest: HistorySearch, val found: HistorySearch)

    private var historySearches: HistorySearches? = null

    /** Those of the computer that shows; another computer's start afresh. */
    private fun historySearches(): HistorySearches {
        val changes = remote.value.computerChanges
        return historySearches?.takeIf { it.computerChanges == changes } ?: HistorySearches(
            changes,
            newest = HistorySearch(viewModelScope, controller::searchHistory),
            found = HistorySearch(viewModelScope, controller::searchHistory),
        ).also { historySearches = it }
    }

    /** The computer's saved conversations, the newest first. */
    internal val history: HistorySearch get() = historySearches().newest

    /** Those that match what the person looks for in Projects. */
    internal val foundHistory: HistorySearch get() = historySearches().found

    /** The session to open for [conversation]; null when its sheet must show instead, as nothing listed has it open or a message can't go along. */
    internal suspend fun openFor(conversation: SavedConversation): String? {
        val open = conversation.session?.takeIf { agents.value?.tree?.placeOf(it) != null } ?: return null
        return open.takeUnless { resumeMessages.staysBehind(conversation.id, open) }
    }

    private var accounts: Pair<Int, AccountsReading>? = null

    /** What the accounts of the computer that shows have left; another computer's are read afresh. */
    internal val accountsReading: AccountsReading
        get() {
            val changes = remote.value.computerChanges
            return accounts?.takeIf { it.first == changes }?.second
                ?: AccountsReading(viewModelScope, controller::setDefaultAccount, controller::readAccounts).also { accounts = changes to it }
        }

    /** Has new agents start as [choice] says, and says so, with a way to [undo][undoable] it. */
    internal fun chooseDefault(choice: DefaultChoice, clock: LocalClock, undoable: Boolean = true) {
        val reading = accountsReading
        var made = false
        val undo = {
            val back = reading.shown.value.accounts?.let(choice::undone)
            when {
                // Another computer shows by now, whose accounts aren't these.
                reading !== accountsReading || back == null ->
                    _messages.trySend(ShortMessage("Couldn't undo that: the accounts may have changed since. Choose the account in Usage."))
                else -> chooseDefault(back, clock, undoable = false)
            }
            Unit
        }
        act(onSuccess = {
            if (made) {
                _messages.trySend(ShortMessage(defaultMade(choice, computer(), clock), undo = undo.takeIf { undoable }))
            } else if (!undoable) {
                _messages.trySend(ShortMessage("Couldn't undo that while another choice is being saved. Choose the account in Usage."))
            }
        }, explain = { e ->
            if (mayHaveBeenDone(e)) "The answer was lost, so new chats may already use another account. Look at which one before you choose again." else explain(e)
        }) { made = reading.choose(choice) }
    }

    /** Follows how [session]'s conversation goes on once it ran out of usage. A change asked for is seen through, whatever shows meanwhile. */
    internal fun limitWaits(session: String): LimitWaits = LimitWaits(
        viewModelScope,
        ask = { controller.readLimitWait(session) },
        decide = { controller.changeLimitWait(session, it) },
    )

    /** Why something about accounts or limits couldn't be read or done, for the person. */
    internal fun explainReading(e: Exception): String = explainHistory(e)

    internal fun explainHistory(e: Exception): String = when (e) {
        is ConnectionLost -> "Not connected to ${computer().ifBlank { "the computer" }}."
        else -> explain(e)
    }

    private val _goingOn = MutableStateFlow<GoingOn?>(null)

    /** The saved conversation the person is going on with, until it shows or they leave it. */
    internal val goingOn: StateFlow<GoingOn?> = _goingOn.asStateFlow()

    /** What was written to go on with saved conversations and not sent. */
    internal val resumeMessages = ResumeMessages(drafts, viewModelScope, { UUID.randomUUID().toString() }) { settings.value.computer }

    /** Starts an agent that goes on with [conversation] from [prompt]. */
    internal fun goOn(conversation: SavedConversation, prompt: String) {
        goOnWith(conversation.id) {
            val started = resumeMessages.send(conversation.id, prompt) { key ->
                controller.resumeConversation(Call.ResumeConversation(conversation.id, prompt, key))
            }
            listed { it.id == started.session || it.agent?.id == started.agent }
        }
    }

    /** Sends [prompt] to [conversation] where it is open on the computer, its agent having ended. */
    internal fun goOnInPlace(conversation: SavedConversation, prompt: String) = goOnWith(conversation.id) {
        val session = broughtBack(checkNotNull(conversation.session)) { back ->
            resumeMessages.send(conversation.id, prompt) { key -> controller.send(back, prompt, SendMode.Send, key = key) }
            back
        }
        listed { it.id == session }
    }

    /** What was gone on with shows, or the person left it. */
    internal fun wentOn() {
        _goingOn.value = null
    }

    /** The session [matches], once the computer lists it; null when it takes too long to. */
    private suspend fun listed(matches: (Session) -> Boolean): String? =
        withTimeoutOrNull(STARTING_WAIT) { remote.mapNotNull { state -> state.sessions?.firstOrNull(matches)?.id }.first() }

    private fun goOnWith(conversation: String, block: suspend () -> String?) {
        if (_goingOn.value?.busy == true) return
        _goingOn.value = GoingOn(conversation, busy = true)
        viewModelScope.launch {
            _goingOn.value = try {
                val session = block()
                GoingOn(
                    conversation,
                    session = session,
                    error = "It started, but ${computer().ifBlank { "the computer" }} hasn't listed it yet. It will show in Projects.".takeIf { session == null },
                )
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                // Refused or unsure, it may be open by now: the list then says so.
                history.again()
                foundHistory.again()
                GoingOn(conversation, error = goOnFailure(e))
            }
        }
    }

    private fun goOnFailure(e: Exception): String =
        if (mayHaveBeenDone(e)) "The answer was lost, so it may have started. Try again to find out; it won't start twice." else explain(e)

    private fun computer(): String = name.value

    private fun optionsFailure(e: Exception): String = when {
        e is RequestFailed && e.code == ErrorCode.UnknownOp -> unknownOpHint(computer())
        // Policy never refuses to say what can start: only a pairing that doesn't allow starting work does.
        e is RequestFailed && e.code == ErrorCode.NotAllowed -> pairAgainToStartWork(computer())
        e is RequestFailed -> "Couldn't find out what can start here. ${e.message.orEmpty()}".trim()
        e is ConnectionLost -> "Not connected to ${computer().ifBlank { "the computer" }}. Trying again once it reconnects."
        else -> e.message ?: "Couldn't find out what can start here."
    }

    private fun act(
        onSuccess: () -> Unit = {},
        onFailure: () -> Unit = {},
        explain: (Exception) -> String = ::explain,
        block: suspend () -> Unit,
    ) = viewModelScope.launch {
        val failure = try {
            failureOf(explain, block)
        } catch (e: CancellationException) {
            onFailure()
            throw e
        }
        // Outside the try, so one never reports both outcomes.
        if (failure == null) {
            onSuccess()
        } else {
            // First, so what [onFailure] has to say isn't covered by it.
            try {
                _messages.send(ShortMessage(failure))
            } finally {
                onFailure()
            }
        }
    }

    /** Runs [block] and says what went wrong, for the person; null when it worked. */
    private suspend fun failureOf(explain: (Exception) -> String = ::explain, block: suspend () -> Unit): String? = try {
        block()
        null
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        explain(e)
    }

    /** Why a change wasn't made, or may have been. */
    private fun explainChange(e: Exception): String = when {
        mayHaveBeenDone(e) && e is ConnectionLost ->
            "The answer was lost, so it may have been done. The chat shows how it stands once the computer is back."
        else -> explain(e)
    }

    private fun explain(e: Exception): String = when {
        e is RequestFailed && e.code == ErrorCode.UnknownOp -> unknownOpHint(computer())
        e is RequestFailed -> e.message ?: "The computer refused."
        e is ConnectionLost -> "Not connected to the computer. Try again once it reconnects."
        else -> e.message ?: "That didn't work."
    }
}

/** How sending a message ended. */
internal sealed interface Sending {
    /** The computer has it. */
    data object Delivered : Sending

    /** What the computer doesn't have of it is a draft again. */
    data object Failed : Sending

    /** It didn't go: the same message, under [key], may have been sent before. */
    data class Doubted(val key: String) : Sending
}

/** Going on with the saved [conversation]: under way, why it failed, or the [session] that has it now. */
internal data class GoingOn(
    val conversation: String,
    val busy: Boolean = false,
    val error: String? = null,
    val session: String? = null,
)

/** A request answered from Attention: a token tells one session's requests apart, not two sessions'. */
internal data class Answering(val session: String, val token: String) {
    companion object {
        fun of(entry: AttentionEntry): Answering? {
            return Answering(entry.session?.id ?: return null, entry.request?.token ?: return null)
        }
    }
}

/** Whether the last try to reach the computer failed, or it has stopped answering. */
private val ConnectionState.failing: Boolean get() = when (this) {
    is ConnectionState.Connecting -> lastFailure != null
    is ConnectionState.Retrying, is ConnectionState.NeedsAction, ConnectionState.Unresponsive -> true
    // The phone is what is offline, but so nothing it asked can be answered.
    ConnectionState.Offline -> true
    ConnectionState.Connected -> false
}

/** How long a computer fails to answer before Attention sets it apart. */
private val AWAY_AFTER = 3.seconds

/** How long a started agent waits to be listed before its channel stops showing it as starting. */
private val STARTING_WAIT = 30.seconds

/** How long an answered request may take to leave the list. */
private val ANSWER_SETTLES = 10.seconds

/** How many notices Clear all acknowledges at once, so a long section doesn't flood the connection. */
private const val ACKNOWLEDGING_AT_ONCE = 4
