package dev.cagents.mobile.android.data

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** The saved [Computers]. [trusted] is the host key trusted at an address, by type, from before computers kept theirs. */
class SettingsStore(context: Context, private val trusted: (hostKeyId: String) -> Pair<String, String>?) {
    private val prefs = context.getSharedPreferences("connection", Context.MODE_PRIVATE)
    private val _computers = MutableStateFlow(read())
    val computers: StateFlow<Computers> = _computers.asStateFlow()

    /** The computer Projects and Work show; incomplete before any is set up. */
    val settings: StateFlow<ConnectionSettings> get() = _settings
    private val _settings = MutableStateFlow(_computers.value.current ?: ConnectionSettings())

    private fun read(): Computers {
        val stored = prefs.getString(COMPUTERS, null) ?: return migrated()
        Computers.of(stored)?.let { return it }
        // Set aside rather than written over.
        prefs.edit().putString(UNREADABLE, stored).apply()
        return migrated()
    }

    /** Kept at once: which computer it is mustn't depend on keys forgotten later. */
    private fun migrated(): Computers = Computers.before(readOne(), trusted).also {
        if (it.current != null) prefs.edit().putString(COMPUTERS, it.stored()).apply()
    }

    /** The one computer, as kept before there could be several. It stays as it was, for an earlier version of the app. */
    private fun readOne() = ConnectionSettings(
        // "host" alone is how settings were kept before there could be several addresses.
        hosts = ConnectionSettings.storedHosts(prefs.getString("hosts", null), prefs.getString("host", null)),
        port = prefs.getInt("port", 22),
        user = prefs.getString("user", "").orEmpty(),
        command = prefs.getString("command", null) ?: ConnectionSettings.DEFAULT_COMMAND,
        name = prefs.getString("name", "").orEmpty(),
    )

    @Synchronized
    fun update(change: (Computers) -> Computers) {
        val next = change(_computers.value)
        if (next == _computers.value) return
        prefs.edit().putString(COMPUTERS, next.stored()).apply()
        _computers.value = next
        _settings.value = next.current ?: ConnectionSettings()
    }

    private companion object {
        const val COMPUTERS = "computers"
        const val UNREADABLE = "computers.unreadable"
    }
}
