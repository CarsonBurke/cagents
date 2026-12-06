package dev.cagents.mobile.android.ui

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.data.CollapsedGroups
import dev.cagents.mobile.android.data.SeenNotices
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.Replacement
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.unknownOpHint
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.SendMode
import kotlinx.coroutines.CancellationException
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

data class PhoneKeyInfo(val openSsh: String, val fingerprint: String, val hardwareBacked: Boolean)

class MainViewModel(app: Application) : AndroidViewModel(app) {
    private val graph = app.graph
    private val controller = graph.controller

    val remote: StateFlow<RemoteState> = controller.state
    val settings: StateFlow<ConnectionSettings> = graph.settings.settings

    /** The sessions as the computer's sidebar arranges them; null until the first list arrives. */
    val tree: StateFlow<AgentsTree?> = remote
        .map { it.sessions to it.projects }
        .distinctUntilChanged()
        .map { (sessions, projects) -> sessions?.let { AgentsTree.of(it, projects) } }
        .flowOn(Dispatchers.Default)
        .stateIn(viewModelScope, SharingStarted.Eagerly, null)

    /** What needs the person, for Attention and its badge. */
    val inbox: StateFlow<AttentionInbox> = remote
        .map { it.sessions.orEmpty() to it.notices }
        .distinctUntilChanged()
        .map { (sessions, notices) -> AttentionInbox.of(sessions, notices) }
        .flowOn(Dispatchers.Default)
        .stateIn(viewModelScope, SharingStarted.Eagerly, AttentionInbox(emptyList(), emptyList(), emptyList()))

    private val collapsedGroups = CollapsedGroups(
        app.getSharedPreferences("agents", android.content.Context.MODE_PRIVATE),
        computer = { settings.value.computer },
    )
    /** The projects and channels collapsed in Agents. */
    val collapsed: StateFlow<Set<String>> = collapsedGroups.collapsed

    fun toggleCollapsed(group: String) = collapsedGroups.toggle(group)

    private val seenNotices = SeenNotices(
        app.getSharedPreferences("attention", android.content.Context.MODE_PRIVATE),
        computer = { settings.value.computer },
    )
    /** Whether Attention has anything waiting or new since the person last looked. */
    val attentionUnseen: StateFlow<Boolean> = combine(inbox, seenNotices.values) { inbox, seen -> inbox.unseen(seen) }
        .distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, false)

    /** The person is looking at [inbox] in Attention: its news is seen. */
    fun attentionSeen(inbox: AttentionInbox) {
        // Only what shows now, so the set doesn't grow with cleared notices.
        // Nothing showing keeps the set: the notices may not have arrived yet,
        // and an ID once cleared doesn't come back.
        if (inbox.news.isNotEmpty()) seenNotices.set(inbox.news)
    }

    /** Clears every notice of [entries] that can be cleared, as each card's Clear would. */
    fun clearAll(entries: List<AttentionEntry>) {
        entries.filter { it.clearable }.flatMap { it.notices }.forEach(::acknowledge)
    }

    init {
        // However the computer changes, by hand or by pairing, its own groups show.
        settings
            .map { it.computer }
            .distinctUntilChanged()
            .onEach {
                collapsedGroups.reload()
                seenNotices.reload()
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

    private val _requestedConversation = MutableStateFlow<String?>(null)
    /** A conversation asked for from outside the app, such as a notification, until it is shown. */
    val requestedConversation: StateFlow<String?> = _requestedConversation.asStateFlow()

    fun requestConversation(session: String) {
        _requestedConversation.value = session
    }

    fun conversationOpened() {
        _requestedConversation.value = null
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
        graph.settings.save(new)
        val changed = !old.sameComputer(graph.settings.settings.value)
        // Drafts were written to the old computer's conversations.
        if (changed) graph.drafts.clear()
        // Closing the old connection may wait on the network.
        viewModelScope.launch(Dispatchers.Default) { controller.restart(computerChanged = changed) }
    }

    fun trustHostKey(failure: ConnectFailure.UnknownHostKey) {
        val settings = settings.value
        graph.hostKeys.pin(listOf(settings.hostKeyId(failure.host.ifEmpty { settings.host })), failure.fingerprint, failure.keyType)
        controller.retryNow()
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

    /** How many screens show each conversation: the same one can be open from Agents and from Attention. */
    private val openScreens = mutableMapOf<String, Int>()

    fun openConversation(session: String) {
        openScreens[session] = (openScreens[session] ?: 0) + 1
        controller.open(session)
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
    suspend fun refreshConversationForRead(session: String) = controller.refreshConversationForRead(session)
    suspend fun readConversation(session: String, checkpoint: String) =
        controller.readConversation(session, checkpoint)
    fun rewatch(session: String) = controller.rewatch(session)

    /** Sends a message; [done] says whether the computer took it. */
    fun send(session: String, text: String, mode: SendMode, image: ImageAttachment?, done: (Boolean) -> Unit) =
        act(onSuccess = { done(true) }, onFailure = { done(false) }) { controller.send(session, text, mode, image) }

    /** Where drafts are kept: for each conversation of each computer, in order, outliving screens. */
    val drafts get() = graph.drafts

    suspend fun readDetail(request: Call.ReadDetail) = controller.readDetail(request)


    fun interrupt(session: String) = act { controller.interrupt(session) }

    fun loadEarlier(session: String) = act { controller.loadEarlier(session) }

    fun answer(session: String, request: String, action: String, answers: List<FieldAnswer>, done: () -> Unit) =
        act(onSuccess = { done() }, onFailure = { done() }) { controller.answer(session, request, action, answers) }

    fun acknowledge(notice: String) = act { controller.acknowledge(notice) }

    private fun act(
        onSuccess: () -> Unit = {},
        onFailure: () -> Unit = {},
        block: suspend () -> Unit,
    ) = viewModelScope.launch {
        // What went wrong, said once the caller knows; null when it worked.
        val failure: String? = try {
            block()
            null
        } catch (e: RequestFailed) {
            if (e.code == ErrorCode.UnknownOp) {
                unknownOpHint(settings.value.let { computerName(it.name, remote.value.welcome?.host, it.host) })
            } else {
                e.message ?: "The computer refused."
            }
        } catch (e: ConnectionLost) {
            "Not connected to the computer. Try again once it reconnects."
        } catch (e: CancellationException) {
            onFailure()
            throw e
        } catch (e: Exception) {
            e.message ?: "That didn't work."
        }
        // Outside the try, so one never reports both outcomes.
        if (failure == null) {
            onSuccess()
        } else {
            onFailure()
            _messages.send(failure)
        }
    }
}
