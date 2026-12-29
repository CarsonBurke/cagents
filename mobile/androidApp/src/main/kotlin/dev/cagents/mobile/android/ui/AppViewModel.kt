package dev.cagents.mobile.android.ui

import android.app.Application
import android.net.Uri
import androidx.compose.runtime.snapshotFlow
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import dev.cagents.mobile.android.ComputerLink
import dev.cagents.mobile.android.ConversationLinks
import dev.cagents.mobile.android.Shared
import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.cleaned
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.Replacement
import dev.cagents.mobile.protocol.MAX_UPLOAD_IMAGES
import kotlin.random.Random
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.flatMapLatest
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** A short message for the person, and the web page it is about, if there is one to open, or what [undo]es what it says was done. */
data class ShortMessage(val text: String, val link: String? = null, val undo: (() -> Unit)? = null)

data class PhoneKeyInfo(val openSsh: String, val fingerprint: String, val hardwareBacked: Boolean)

/**
 * What the app shows across the computers it follows, and what is the
 * phone's own: which computer was used last, one Attention list, pairing, and the key the phone signs in with. Each computer's own screens
 * have a [MainViewModel], kept for as long as the computer is.
 */
class AppViewModel(app: Application) : AndroidViewModel(app) {
    private val graph = app.graph

    private class Held(val link: ComputerLink, val vm: MainViewModel, val store: ViewModelStore, val messages: Job)

    private var held = emptyList<Held>()
    private val _computers = MutableStateFlow<List<MainViewModel>>(emptyList())

    /** The computers, in the order they were added. */
    val computers: StateFlow<List<MainViewModel>> = _computers.asStateFlow()

    private val _messages = Channel<ShortMessage>(Channel.BUFFERED)

    /** Short messages for a snackbar, such as why an action failed, and with several computers on which. */
    val messages: Flow<ShortMessage> = _messages.receiveAsFlow()

    init {
        // At once for those there are, so the first screen has its computer.
        viewModelScope.launch(Dispatchers.Main.immediate) { graph.computers.all.collect(::hold) }
    }

    /** The computer used last, where a new chat starts out; null before any is set up. */
    val current: StateFlow<MainViewModel?> = combine(computers, graph.settings.computers) { all, saved -> shown(all, saved.current) }
        .stateIn(viewModelScope, SharingStarted.Eagerly, shown(computers.value, graph.settings.computers.value.current))

    private fun shown(all: List<MainViewModel>, chosen: ConnectionSettings?) =
        all.firstOrNull { it.id == chosen?.computerId } ?: all.firstOrNull()

    fun byId(computer: String): MainViewModel? = computers.value.firstOrNull { it.id == computer }

    /** What Attention and the list of computers say of each. */
    @OptIn(ExperimentalCoroutinesApi::class)
    internal val standings: StateFlow<List<Standing>> = computers
        .flatMapLatest { all -> if (all.isEmpty()) flowOf(emptyList()) else combine(all.map { it.standing }) { it.toList() } }
        .stateIn(viewModelScope, SharingStarted.Eagerly, computers.value.map { it.standing.value })

    /** What needs the person on any of them, for Attention and its badge. */
    internal val attention: StateFlow<MergedAttention> = standings
        .map(MergedAttention::of)
        .stateIn(viewModelScope, SharingStarted.Eagerly, MergedAttention.of(standings.value))

    /** The projects several of them have; see [LocalRepeatedProjects]. */
    val repeated: StateFlow<Set<String>> = standings
        .map { all -> repeatedProjects(all.map { one -> one.link.projects.orEmpty().map { it.name } }) }
        .stateIn(viewModelScope, SharingStarted.Eagerly, emptySet())

    private val workPrefs = app.getSharedPreferences("work", android.content.Context.MODE_PRIVATE)
    private val _showsBranches = MutableStateFlow(workPrefs.getBoolean("branches", false))

    /** Whether Work shows the branches no pull request names, rather than the pull requests. */
    val showsBranches: StateFlow<Boolean> = _showsBranches.asStateFlow()

    fun showBranches(show: Boolean) {
        _showsBranches.value = show
        workPrefs.edit().putBoolean("branches", show).apply()
    }

    private val _reading = MutableStateFlow(emptyMap<Destination, List<WorkPlace>>())

    /**
     * The work a destination's list showed when one of it was opened, in the
     * list's order. It stays while the person goes through it, so what is
     * merged or touched meanwhile moves nothing under them.
     */
    val reading: StateFlow<Map<Destination, List<WorkPlace>>> = _reading.asStateFlow()

    fun read(from: Destination, places: List<WorkPlace>) = _reading.update { it + (from to places) }

    /** Has one [MainViewModel] for each of [links], and lets go of the rest. */
    private fun hold(links: List<ComputerLink>) {
        val gone = held.filter { it.link !in links }
        held = links.map { link -> held.firstOrNull { it.link === link } ?: follow(link) }
        _computers.value = held.map { it.vm }
        // Once no screen can be given it any more.
        gone.forEach(::letGo)
    }

    private fun follow(link: ComputerLink): Held {
        val store = ViewModelStore()
        val vm = ViewModelProvider.create(store, viewModelFactory { initializer { MainViewModel(getApplication(), link) } })[MainViewModel::class]
        val messages = viewModelScope.launch {
            vm.messages.collect { message ->
                val name = vm.name.value
                _messages.send(if (computers.value.size > 1 && name !in message.text) message.copy(text = "$name: ${message.text}") else message)
            }
        }
        return Held(link, vm, store, messages)
    }

    private fun letGo(held: Held) {
        held.messages.cancel()
        held.store.clear()
    }

    override fun onCleared() = held.forEach(::letGo)

    /** A chat was started on [computer], where the next one starts out too. */
    fun usedLast(computer: String) = graph.computers.update { all -> all.byId(computer)?.let { all.choosing(it.key) } ?: all }

    /** Calls [computer] [name] on this phone. */
    fun rename(computer: String, name: String) = graph.computers.update { all -> all.byId(computer)?.let { all.naming(it.key, name) } ?: all }

    /** How many messages to [computer] this phone keeps that weren't sent. */
    suspend fun unsent(computer: String): Int = byId(computer)?.unsent() ?: 0

    /** Takes [computer] off this phone, with everything kept for it. */
    fun remove(computer: String) {
        graph.computers.update { all -> all.byId(computer)?.let { all.removing(it.key) } ?: all }
        forgetPictures(computer)
    }

    /**
     * Saves how a computer is reached, as typed by hand: [computer] in a new
     * way, or, when null, another one, which then shows.
     */
    fun save(new: ConnectionSettings, computer: String?) = graph.computers.update { all ->
        val old = known(all, new, computer)
        saved(all, new, computer).also { saved ->
            val now = saved.all.firstOrNull { it !in all.all }
            if (old == null || now == null) return@also
            graph.hostKeys.carry(now.hosts.associate { old.copy(port = now.port).hostKeyId(it) to now.hostKeyId(it) })
            // A key trusted for another computer once at an address new to this one doesn't vouch for it.
            graph.hostKeys.forget(now.strangers(besides = old.hostKeyIds, graph.hostKeys::typedKey))
        }
    }

    /**
     * Whether [save] would make [computer] another one, as another account on
     * it is, so what the phone keeps for the old one goes.
     */
    fun replaces(new: ConnectionSettings, computer: String): Boolean = graph.settings.computers.value.let { all ->
        all.byId(computer)?.let { old -> saved(all, new, computer).byKey(old.key) == null } ?: false
    }

    private fun known(all: Computers, new: ConnectionSettings, computer: String?) =
        computer?.let(all::byId) ?: all.all.firstOrNull { it.reach == new.cleaned().reach }

    private fun saved(all: Computers, new: ConnectionSettings, computer: String?): Computers {
        val old = known(all, new, computer)
        // The fields say nothing of what it is called, nor, set up over again, of how its key was learned.
        val kept = new.copy(name = old?.name.orEmpty(), paired = new.paired || (computer == null && old?.paired == true))
        return all.saving(kept, known = old, show = computer == null)
    }

    /** A message on its way from the sheet's [from] to another computer's. */
    private class Handover(val from: NewWorkRun, val job: Job)

    private var handovers = emptyList<Handover>()

    /**
     * [target]'s sheet goes on with in [project] on [computer], with what was
     * written in it, which stays here until it is kept there. Null when that
     * computer is no longer on the phone.
     */
    internal fun startOn(target: NewWorkTarget, computer: String, project: String): NewWorkTarget? {
        val to = byId(computer) ?: return null
        val from = byId(target.computer)
        val next = NewWorkTarget.of(project, computer = computer, about = target.about)
        val left = from?.newWork(target)
        val run = to.newWork(next)
        // Back where a message hasn't left yet, it stays there.
        handovers.filter { it.from === run }.forEach { it.job.cancel() }
        val before = handovers.map { it.job }
        val job = viewModelScope.launch {
            // What is still on its way to the sheet left goes along too.
            before.joinAll()
            if (left != null) {
                // A photo or file just chosen goes along.
                snapshotFlow { left.attached.reading }.first { !it }
                val written = left.written.isNotEmpty() || !left.attached.isEmpty
                if (written && run.take(left.prompt, left.attached)) {
                    run.named = left.named
                    left.handedOver()
                }
            }
            from?.closeNewWork(target.sheet)
        }
        handovers = handovers.filter { it.job.isActive } + listOfNotNull(left?.let { Handover(it, job) })
        return next
    }

    /** What another app shared, until the person says which chat it goes to. */
    val shared: StateFlow<Shared?> = graph.sharedIn.offered

    /** Shared before there is a computer, it waits for one. */
    fun sharedTooEarly() {
        _messages.trySend(ShortMessage("Pair with a computer first. Then choose which chat this goes to."))
    }

    /** The person wants [shared] nowhere. */
    fun dropShared(shared: Shared) = graph.sharedIn.settled(shared)

    /** Adds [shared] to what is being written to [session] on [computer], and shows it there. */
    fun addShared(shared: Shared, computer: String, session: String) {
        graph.sharedIn.opens(null)
        graph.sharedIn.give(shared, computer, session)
        graph.conversationLinks.request(computer, session)
    }

    /** [projectToBeginIn] on the computers that can start a chat now, [first] before the others, or on that one [alone]. */
    internal fun projectToBeginIn(first: String, alone: Boolean = false): PlacedProject? = projectToBeginIn(
        computers.value.filter { vm -> (!alone || vm.id == first) && vm.standing.value.run { link.canStartChat && !away } }
            .map { vm -> vm.remote.value.let { OpenWork(vm.id, it.projects.orEmpty(), it.sessions.orEmpty()) } },
        first,
    )

    /**
     * A new chat whose first message has the words and files of [shared], on
     * [computer] or on another where it has no project to start in;
     * null when the last one's message is still on its way there, or the
     * computer is no longer on the phone.
     */
    internal suspend fun startWithShared(shared: Shared, computer: String): NewWorkTarget? {
        val used = byId(computer) ?: return null
        val last = used.projectToStartIn()
        val place = if (last != null) PlacedProject(computer, last) else projectToBeginIn(computer)
        val vm = place?.let { byId(it.computer) } ?: used
        val target = NewWorkTarget.of(place?.project, computer = vm.id)
        val run = vm.newWork(target)
        if (!run.take(shared.text)) return null
        run.attached.addFiles(getApplication(), shared.files.map(Uri::parse), MAX_UPLOAD_IMAGES) { rest ->
            // The app went first: the person says again where these go.
            if (graph.sharedIn.offered.value == null) graph.sharedIn.offer(Shared(files = rest.map(Uri::toString)))
        }
        graph.sharedIn.opens(target.sheet)
        graph.sharedIn.settled(shared)
        return target
    }

    /** A conversation the app's own notification asked for, until it is shown. */
    val requestedConversation: StateFlow<ConversationLinks.Requested?> = graph.conversationLinks.requested

    /** It shows, in place of whatever was open over the lists: it is what the person wants now. */
    fun conversationOpened(shown: ConversationLinks.Requested) {
        endDeciding()
        graph.conversationLinks.opened(shown)
    }

    /** A session whose request is open over the Attention list, on [computer]. */
    data class Deciding(val computer: String, val session: String)

    private val _deciding = MutableStateFlow<Deciding?>(null)

    /**
     * What is open over the Attention list, to answer it there. Kept here
     * since the app lock takes the screen away while a notification can
     * still open something else.
     */
    val deciding: StateFlow<Deciding?> = _deciding.asStateFlow()

    fun decide(computer: String, session: String) {
        _deciding.value = Deciding(computer, session)
    }

    fun endDeciding() {
        _deciding.value = null
    }

    private val _phoneKey = MutableStateFlow<Result<PhoneKeyInfo>?>(null)
    val phoneKey: StateFlow<Result<PhoneKeyInfo>?> = _phoneKey.asStateFlow()

    private val _phoneKeyBusy = MutableStateFlow(false)
    /** Whether the phone's key is being loaded again or made anew. */
    val phoneKeyBusy: StateFlow<Boolean> = _phoneKeyBusy.asStateFlow()

    private val _newPhoneKeys = Channel<Unit>(Channel.CONFLATED)
    /** Each time the person made a new key, to show it to them. */
    val newPhoneKeys: Flow<Unit> = _newPhoneKeys.receiveAsFlow()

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
                    _messages.trySend(ShortMessage("Made a new key. Pair again with each of your computers, or add the new key there."))
                    _newPhoneKeys.trySend(Unit)
                    graph.exportPublicKeyForDevelopment()
                }
                // Connections held up for want of a usable key try again with this one.
                if (failedBefore) graph.computers.all.value.forEach { it.controller.retryNow() }
            } finally {
                _phoneKeyBusy.value = false
            }
        }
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
}
