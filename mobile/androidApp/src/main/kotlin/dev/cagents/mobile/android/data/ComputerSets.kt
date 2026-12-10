package dev.cagents.mobile.android.data

import android.content.SharedPreferences
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** Where a [ComputerSet] keeps its sets, by key. */
interface SetStore {
    fun read(key: String): Set<String>
    fun write(key: String, values: Set<String>)
}

/** A [SetStore] in [prefs]. */
class PreferencesSetStore(private val prefs: SharedPreferences) : SetStore {
    override fun read(key: String): Set<String> = prefs.getStringSet(key, emptySet()).orEmpty().toSet()
    override fun write(key: String, values: Set<String>) {
        prefs.edit().putStringSet(key, values).apply()
    }
}

/**
 * A set of strings kept for each computer across launches.
 *
 * It holds one computer's set at a time, the one [load] names along with
 * the [dev.cagents.mobile.client.RemoteState.computerChanges] of what the
 * app shows of it. A change carries the count of what it was made from, and
 * one made from another computer's is dropped: between a switch and what is
 * shown catching up, the old computer's IDs can't land under the new one's
 * key, nor the reverse.
 */
open class ComputerSet(private val store: SetStore, private val prefix: String, computer: String, changes: Int) {
    private var key = keyOf(computer)
    private var changes = changes
    private val _values = MutableStateFlow(store.read(key))
    val values: StateFlow<Set<String>> = _values.asStateFlow()

    // The computer's identity joins its parts with NULs, which the
    // preferences' XML can't hold.
    private fun keyOf(computer: String) = prefix + ConnectionSettings.idOf(computer)

    /** Holds [computer]'s set, as what the app shows turns to it after [changes] changes of computer. */
    @Synchronized
    fun load(computer: String, changes: Int) {
        if (changes == this.changes) return
        this.changes = changes
        key = keyOf(computer)
        _values.value = store.read(key)
    }

    /** Sets the set to [next], made from what showed after [changes] changes of computer; dropped if that's another's. */
    @Synchronized
    fun set(next: Set<String>, changes: Int) {
        if (changes != this.changes || next == _values.value) return
        _values.value = next
        store.write(key, next)
    }

    /** Sets the set to what [change] makes of it, as for [set]. */
    @Synchronized
    fun update(changes: Int, change: (Set<String>) -> Set<String>) = set(change(_values.value), changes)
}

/**
 * The projects and channels the person collapsed in Agents, for each
 * computer, kept across launches as the desktop sidebar keeps its own.
 * Everything starts expanded.
 */
class CollapsedGroups(store: SetStore, computer: String, changes: Int) : ComputerSet(store, "collapsed/", computer, changes) {
    /** Group keys, as [projectKey] and [channelKey] make them. */
    val collapsed: StateFlow<Set<String>> get() = values

    fun toggle(group: String, changes: Int) = update(changes) { if (group in it) it - group else it + group }

    companion object {
        fun projectKey(id: String) = "project/$id"
        fun channelKey(id: String) = "channel/$id"
    }
}

/**
 * The notices Attention showed as news when the person last looked at it,
 * for each computer, so its dot marks only what came since.
 */
class SeenNotices(store: SetStore, computer: String, changes: Int) : ComputerSet(store, "seen/", computer, changes)

/** Requests and notices actually shown in the lists, for quiet notification posts. */
class SeenAlerts(store: SetStore, computer: String, changes: Int) : ComputerSet(store, PREFIX, computer, changes) {
    companion object {
        private const val PREFIX = "seen-alerts/"

        /** Read at post time, including when a wake starts a fresh app process. */
        fun read(store: SetStore, computerId: String): Set<String> = store.read(PREFIX + computerId)
    }
}

/**
 * The problems sessions still report that the person cleared from
 * Attention, for each computer, as
 * [dev.cagents.mobile.client.AttentionInbox.problemKey] names them. The
 * computer keeps no notice of them to acknowledge, so the phone remembers.
 */
class DismissedProblems(store: SetStore, computer: String, changes: Int) : ComputerSet(store, "dismissed/", computer, changes)
