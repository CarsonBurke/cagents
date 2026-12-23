package dev.cagents.mobile.android

import dev.cagents.mobile.android.data.Computers
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.SavedComputers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** What the app runs for one computer. */
interface Followed {
    /** The computer as it is saved now. Its [ConnectionSettings.key] never changes: another key is another computer. */
    val settings: StateFlow<ConnectionSettings>

    /** It is called or reached another way now. */
    fun changed(now: ConnectionSettings)
}

/**
 * What the app runs for each saved computer, in their order. Each has its
 * own for as long as it is saved, so a slow or unreachable one holds up no
 * other, and nothing of one is ever at hand for another. Once a computer is
 * no longer saved, or turns out to be another, [end] takes what it ran.
 */
class FollowedComputers<T : Followed>(
    private val store: SavedComputers,
    private val make: (ConnectionSettings) -> T,
    private val end: (T) -> Unit,
) {
    private val _all = MutableStateFlow(store.computers.value.all.map(make))
    val all: StateFlow<List<T>> = _all.asStateFlow()

    fun byId(computerId: String): T? = all.value.firstOrNull { it.settings.value.computerId == computerId }

    fun byKey(key: String): T? = all.value.firstOrNull { it.settings.value.key == key }

    /** Changes the saved computers, and has [all] in line with them before it returns. */
    @Synchronized
    fun update(change: (Computers) -> Computers) {
        store.update(change)
        val saved = store.computers.value.all
        val before = _all.value
        if (before.map { it.settings.value } == saved) return
        val next = saved.map { settings -> before.firstOrNull { it.settings.value.key == settings.key }?.also { it.changed(settings) } ?: make(settings) }
        _all.value = next
        before.filter { it !in next }.forEach(end)
    }
}
