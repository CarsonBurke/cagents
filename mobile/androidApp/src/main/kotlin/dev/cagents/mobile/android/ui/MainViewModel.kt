package dev.cagents.mobile.android.ui

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.data.CollapsedGroups
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.DismissedProblems
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.PreferencesSetStore
import dev.cagents.mobile.android.data.PreferencesStartStore
import dev.cagents.mobile.android.data.PreferencesTextStore
import dev.cagents.mobile.android.data.SettledRequests
import dev.cagents.mobile.android.data.StartsUnderWay
import dev.cagents.mobile.android.data.SeenAlerts
import dev.cagents.mobile.android.data.SeenNotices
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.push.PushRegistrar
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.Replacement
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.AgentStates
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.AnswerTurns
import dev.cagents.mobile.client.AccountsReading
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.HistorySearch
import dev.cagents.mobile.client.LimitWaits
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.SessionMoves
import dev.cagents.mobile.client.SettledRequest
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.Started
import dev.cagents.mobile.client.StepProblem
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.client.mayHaveBeenDone
import dev.cagents.mobile.client.WorkStep
import dev.cagents.mobile.client.answerFailure
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.describe
import dev.cagents.mobile.client.pairAgainToStartWork
import dev.cagents.mobile.client.placeOf
import dev.cagents.mobile.client.unknownOpHint
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.TerminalHistory
import dev.cagents.mobile.protocol.Work
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.launchIn
import kotlinx.coroutines.flow.onEach
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.random.Random
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.withTimeoutOrNull

data class PhoneKeyInfo(val openSsh: String, val fingerprint: String, val hardwareBacked: Boolean)

class MainViewModel(app: Application) : AndroidViewModel(app) {
    private val graph = app.graph
    private val controller = graph.controller

    val remote: StateFlow<RemoteState> = controller.state

    /** Notifications: whether the computer offers them, and their state. */
    val push: PushRegistrar = graph.push
    val settings: StateFlow<ConnectionSettings> = graph.settings.settings

    /** [tree], the problems the person cleared in Attention, which its marks leave out, and what each agent is doing. */
    internal data class Agents(val tree: AgentsTree, val computerChanges: Int, val dismissed: Set<String>, val states: AgentStates)

    /** What [Agents] is made from. */
    private data class Listed(val sessions: List<Session>?, val projects: List<Project>?, val notices: List<Notice>, val computerChanges: Int)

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
        .map { Listed(it.sessions, it.projects, it.notices, it.computerChanges) }
        .distinctUntilChanged()
        .map { listed -> listed.sessions?.let { AgentsTree.of(it, listed.projects) to listed } }
        .combine(dismissedProblems.values) { arranged, dismissed ->
            arranged?.let { (tree, listed) ->
                Agents(tree, listed.computerChanges, dismissed, AgentStates.of(tree, listed.notices, dismissed))
            }
        }
        .flowOn(Dispatchers.Default)
        .stateIn(viewModelScope, SharingStarted.Eagerly, null)

    private val _moved = MutableStateFlow<Map<String, String>>(emptyMap())

    /** Sessions that went on under another id while the app ran, oldest first: from the old one to the new. */
    internal val moved: StateFlow<Map<String, String>> = _moved.asStateFlow()

    /** What writes the draft of each conversation open now, by session. */
    internal val openDrafts = mutableListOf<Pair<String, () -> Unit>>()

    /** What is being sent to each conversation, outliving its screens. Made before moves are followed, which it follows too. */
    internal val outgoing = OutgoingMessages()

    /** The messages that weren't sent or may not have been, also from before the app last ended. */
    internal val unconfirmed = UnconfirmedMessages(
        graph.sends,
        graph.drafts,
    ) { _messages.trySend(it) }

    /** The id [session] goes by now; null when it hasn't changed. */
    internal fun wentTo(session: String): String? = generateSequence(moved.value[session]) { moved.value[it] }.lastOrNull()

    /** The id [session] goes by now, changed or not. */
    private fun now(session: String): String = wentTo(session) ?: session

    /** Follows sessions to their new ids, each with the draft written to it. */
    private suspend fun followMoves() {
        val moves = SessionMoves()
        var computer = remote.value.computerChanges
        remote.map { it.sessions to it.computerChanges }.distinctUntilChanged().collect { (sessions, changes) ->
            if (changes != computer) {
                computer = changes
                moves.clear()
                _moved.value = emptyMap()
            }
            val gone = moves.follow(sessions ?: return@collect)
            gone.forEach { (from, to) ->
                // What was typed a moment ago goes along.
                openDrafts.filter { it.first == from }.forEach { (_, keep) -> keep() }
                drafts.move(settings.value.computer, from, to)
                outgoing.moved(from, to)
                unconfirmed.moved(from, to)
            }
            // One that is back under an earlier id is there, so following never leads round in a circle.
            if (gone.isNotEmpty()) _moved.update { it - gone.values.toSet() + gone }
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
                if (unsure > 0) _messages.send("The answer was lost. What wasn’t cleared shows here once the computer is back.")
                return@launch
            }
            val why = failures.first()
            _messages.send(if (notices.size == 1) why else "Couldn't clear ${failures.size} of ${notices.size}. $why")
        }
    }

    init {
        viewModelScope.launch { followMoves() }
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

    /** A conversation the app's own notification asked for, until it is shown. */
    val requestedConversation: StateFlow<String?> = graph.conversationLinks.requested

    /** It shows, in place of whatever was open over the lists: it is what the person wants now. */
    fun conversationOpened(session: String) {
        endDeciding()
        graph.conversationLinks.opened(session)
    }

    /** The session whose request is open over the Attention list, with its computer's ID. */
    private val decidingOn = MutableStateFlow<Pair<String, String>?>(null)

    /**
     * The session whose request is open over the Attention list, to answer
     * it there. Kept here since the app lock takes the screen away while a
     * notification can still open something else.
     */
    val deciding: StateFlow<String?> = combine(decidingOn, settings) { on, settings ->
        // Another computer's session means nothing here.
        on?.takeIf { it.first == settings.computerId }?.second
    }.stateIn(viewModelScope, SharingStarted.Eagerly, null)

    fun decide(session: String) {
        decidingOn.value = settings.value.computerId to session
    }

    fun endDeciding() {
        decidingOn.value = null
    }

    private val _phoneKey = MutableStateFlow<Result<PhoneKeyInfo>?>(null)
    val phoneKey: StateFlow<Result<PhoneKeyInfo>?> = _phoneKey.asStateFlow()

    private val _phoneKeyBusy = MutableStateFlow(false)
    /** Whether the phone's key is being loaded again or made anew. */
    val phoneKeyBusy: StateFlow<Boolean> = _phoneKeyBusy.asStateFlow()

    private val _newPhoneKeys = Channel<Unit>(Channel.CONFLATED)
    /** Each time the person made a new key, to show it to them. */
    val newPhoneKeys: Flow<Unit> = _newPhoneKeys.receiveAsFlow()

    /** The fingerprint trusted at each of the configured computer's addresses that has one, in their order. */
    val pinnedFingerprints: StateFlow<Map<String, String>> = combine(settings, graph.hostKeys.revision) { settings, _ ->
        settings.hosts.mapNotNull { host -> graph.hostKeys.pinned(settings.hostKeyId(host))?.let { host to it } }.toMap()
    }.stateIn(viewModelScope, SharingStarted.Eagerly, emptyMap())

    private val _manualSetup = MutableStateFlow(false)
    /** Whether Settings shows the fields for setting up a computer by hand, rather than leading with pairing. */
    val manualSetup: StateFlow<Boolean> = _manualSetup.asStateFlow()

    fun showManualSetup(show: Boolean = true) {
        _manualSetup.value = show
    }

    /**
     * Pairing codes other apps opened this one with, by offer, until a
     * pairing screen takes them. Kept here rather than in the screen's
     * route, which is saved with the activity, so a code's one-time key is
     * never written out.
     */
    private val offeredLinks = mutableMapOf<Long, String>()

    private val _pairingOffer = MutableStateFlow<Long?>(null)
    /** The newest pairing code offered, to open a pairing screen for. */
    val pairingOffer: StateFlow<Long?> = _pairingOffer.asStateFlow()

    fun openPairingLink(link: String) {
        // Random, so no offer matches a pairing screen restored from before
        // the process was restarted.
        val offer = Random.nextLong(1, Long.MAX_VALUE)
        offeredLinks[offer] = link
        _pairingOffer.value = offer
    }

    /** The pairing code for [offer], once; null after that, or after the process was restarted. */
    fun takePairingLink(offer: Long): String? {
        if (_pairingOffer.value == offer) _pairingOffer.value = null
        return offeredLinks.remove(offer)
    }

    /** Shows [message] briefly, as for a control the computer can't serve yet. */
    fun tell(message: String) {
        _messages.trySend(message)
    }

    private val _messages = Channel<String>(Channel.BUFFERED)
    /** Short messages for a snackbar, such as why an action failed. */
    val messages = _messages.receiveAsFlow()

    init {
        reloadPhoneKey()
    }

    /** Loads the phone's key again, such as after a failure that may have passed. */
    fun reloadPhoneKey() = changePhoneKey { PhoneKey.reload(getApplication()) }

    /** Loads the phone's key again if it failed, since the failure may have passed. */
    fun recheckPhoneKey() {
        if (_phoneKey.value?.isFailure == true) reloadPhoneKey()
    }

    /**
     * Makes a new key in place of one that fails to load. Computers that
     * trusted the old key must be told of the new one.
     */
    fun makeNewPhoneKey() = changePhoneKey { PhoneKey.replace(getApplication()) }

    /** Unless the key is already changing, runs [change] off the main thread and shows the key it leaves. */
    private fun changePhoneKey(change: () -> Replacement) {
        if (_phoneKeyBusy.value) return
        _phoneKeyBusy.value = true
        viewModelScope.launch {
            try {
                val result = withContext(Dispatchers.IO) { runCatching(change) }
                val failedBefore = _phoneKey.value?.isFailure == true
                _phoneKey.value = result.map { PhoneKeyInfo(it.key.openSsh, it.key.fingerprint, it.key.hardwareBacked) }
                val replacement = result.getOrNull() ?: return@launch
                if (replacement.made) {
                    _messages.trySend("Made a new key. Pair again with your computer, or add the new key there.")
                    _newPhoneKeys.trySend(Unit)
                    graph.exportPublicKeyForDevelopment()
                }
                // A connection held up for want of a usable key tries again with this one.
                if (failedBefore && settings.value.isComplete) controller.retryNow()
            } finally {
                _phoneKeyBusy.value = false
            }
        }
    }

    fun saveSettings(new: ConnectionSettings) {
        val old = graph.settings.settings.value
        graph.settings.update { computers ->
            computers.saving(new, known = computers.current).also { saved ->
                val now = saved.current!!
                graph.hostKeys.carry(now.hosts.associate { old.copy(port = now.port).hostKeyId(it) to now.hostKeyId(it) })
                // A key trusted for another computer once at an address new to this one doesn't vouch for it.
                graph.hostKeys.forget(now.strangers(besides = old.hostKeyIds, graph.hostKeys::typedKey))
            }
        }
        val now = graph.settings.settings.value
        // Another account's drafts go. Whether another address is another computer shows when it answers.
        if (old.isComplete && !old.sameComputer(now)) {
            graph.drafts.clear()
            graph.sends.forgetAll(old.computer)
        }
        val changed = old.reach != now.reach
        // Closing the old connection may wait on the network.
        viewModelScope.launch(Dispatchers.Default) { controller.restart(computerChanged = changed) }
    }

    fun trustHostKey(failure: ConnectFailure.UnknownHostKey) {
        val before = settings.value
        graph.settings.update { it.trusting(before.key, failure.keyType, failure.fingerprint) }
        val settings = settings.value
        graph.hostKeys.pin(listOf(settings.hostKeyId(failure.host.ifEmpty { settings.host })), failure.fingerprint, failure.keyType)
        if (settings.sameComputer(before)) {
            controller.retryNow()
        } else {
            // Another computer answers there now: nothing written for the old one goes to it.
            graph.drafts.clear()
            graph.sends.forgetAll(before.computer)
            viewModelScope.launch(Dispatchers.Default) { controller.restart(computerChanged = true) }
        }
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

    /** Why a step with a branch wasn't taken, or may not have been, for the person. */
    internal fun stepFailure(step: WorkStep, e: Exception): StepProblem {
        val lost = mayHaveBeenDone(e)
        return StepProblem(step, if (lost && e is ConnectionLost) "The answer was lost, so it may have been done." else explain(e), lost)
    }

    private val workPrefs = app.getSharedPreferences("work", android.content.Context.MODE_PRIVATE)
    private val _sectionsOpen = MutableStateFlow(workPrefs.getBoolean("sections_open", false))

    /** Whether the person has descriptions open with every section, rather than folded to its first sentence. */
    val sectionsOpen: StateFlow<Boolean> = _sectionsOpen.asStateFlow()

    fun openSections(open: Boolean) {
        _sectionsOpen.value = open
        workPrefs.edit().putBoolean("sections_open", open).apply()
    }

    private val _showsBranches = MutableStateFlow(workPrefs.getBoolean("branches", false))

    /** Whether Work shows the branches no pull request names, rather than the pull requests. */
    val showsBranches: StateFlow<Boolean> = _showsBranches.asStateFlow()

    fun showBranches(show: Boolean) {
        _showsBranches.value = show
        workPrefs.edit().putBoolean("branches", show).apply()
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
                Before.Arrived -> return@launch done(Sending.Delivered)
                is Before.Doubt -> return@launch done(Sending.Doubted(before.key))
            }
            val text = draft.text.trim()
            val chat = remote.value.sessions?.firstOrNull { it.id == session }?.let(::sessionTitle) ?: "Conversation"
            val sent = unconfirmed.begin(computer, now(session), chat, draft)
            key = sent
            val goes: suspend (String?) -> Unit = { service -> unconfirmed.goes(sent, service) }
            if (draft.files.isEmpty()) {
                controller.send(session, text, mode, draft.images, sent, goes)
            } else {
                controller.sendFiles(session, text, mode, draft.images, draft.files.map(drafts::outgoing), progress, sent, goes)
            }
        } catch (e: CancellationException) {
            // The app is closing, unless the person stopped it: next time it says so.
            done(Sending.Failed)
            throw e
        } catch (e: Exception) {
            val maybe = key?.let { unconfirmed.mayHaveArrived(it, e) } ?: false
            // Put away, the person is told once they are back; see [UnsentMessageDialog].
            val looking = graph.inForeground
            key?.let { if (maybe) unconfirmed.lost(it, told = looking) else unconfirmed.ended(it) }
            done(Sending.Failed)
            when {
                maybe && !looking -> {}
                maybe -> _messages.send("Your message may have been sent: the computer didn’t confirm it. Check the chat before sending it again.")
                draft.files.isNotEmpty() && e is RequestFailed && wentTo(session) != null ->
                    _messages.send("The chat moved while your files were on their way, so your message wasn’t sent. Send it again.")
                else -> _messages.send(explain(e))
            }
            return@launch
        }
        done(Sending.Delivered)
        // Only once the draft is gone from the phone: one that came back without this would go twice.
        withContext(NonCancellable) {
            drafts.written()
            unconfirmed.ended(key)
        }
    }

    /** Stops the message to [session] while its files are still on their way; the draft stays. */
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
        done: (Boolean) -> Unit,
    ) {
        val changes = remote.value.computerChanges
        openConversation(session)
        act(
            onSuccess = {
                closeConversation(session)
                settled?.let { settledRequests.add(it, changes) }
                done(true)
            },
            onFailure = {
                closeConversation(session)
                done(false)
            },
            explain = { answerFailure(it, computer()) },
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
                _messages.send(answerFailure(e, computer()))
            } finally {
                _answering.update { it - key }
            }
        }
    }

    /** The New chat sheets' runs, kept across rotation; what their starts hold also outlives the app. */
    private val newWork = NewWorkRuns(
        StartsUnderWay(PreferencesStartStore(app.getSharedPreferences("starts", android.content.Context.MODE_PRIVATE))),
    ) { target, kept, finished, keep ->
        NewWorkRun(
            sheet = target.sheet,
            keeper = DraftKeeper(drafts, settings.value.computer, target.draft, viewModelScope),
            scope = viewModelScope,
            starter = WorkStarter(controller, { UUID.randomUUID().toString() }, kept?.memory ?: StartMemory()),
            restoredError = kept?.error,
            finished = finished,
            options = StartOptions(viewModelScope, controller::workOptions, ::optionsFailure),
            describe = { failure -> failure.describe(computer(), withheld = remote.value.withholds(Feature.StartWork)) },
            onStarted = ::followStart,
            keep = keep,
        )
    }

    /** What [target]'s sheet has loaded and started; see [NewWorkRuns.open]. */
    internal fun newWork(target: NewWorkTarget): NewWorkRun = newWork.open(target, settings.value.computerId)

    internal fun closeNewWork(sheet: String) = newWork.close(sheet)

    /** The project a chat was last started in from this phone, by computer. */
    private val startedIn = PreferencesTextStore(app.getSharedPreferences("started-in", android.content.Context.MODE_PRIVATE))

    /**
     * Where a chat not asked for in any one project starts: the project the
     * phone last started one in, or the computer's only one. Otherwise null,
     * for the person to choose.
     */
    internal fun projectToStartIn(): String? =
        projectToStartIn(startedIn.read(settings.value.computerId), remote.value.projects.orEmpty().map { it.id })

    /** A chat was started in [project]; see [projectToStartIn]. */
    internal fun startedIn(project: String) = startedIn.write(settings.value.computerId, project)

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
                ?: AccountsReading(viewModelScope, controller::readAccounts).also { accounts = changes to it }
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

    /** Reopens [conversation] where it is open on the computer, its provider having stopped. */
    internal fun reopen(conversation: SavedConversation) = goOnWith(conversation.id) {
        val session = controller.reopenConversation(checkNotNull(conversation.session))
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

    private fun computer(): String = settings.value.let { computerName(it.name, remote.value.welcome?.host, it.host) }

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
            onFailure()
            _messages.send(failure)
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

/** How long a started agent waits to be listed before its channel stops showing it as starting. */
private val STARTING_WAIT = 30.seconds

/** How long an answered request may take to leave the list. */
private val ANSWER_SETTLES = 10.seconds

/** How many notices Clear all acknowledges at once, so a long section doesn't flood the connection. */
private const val ACKNOWLEDGING_AT_ONCE = 4
