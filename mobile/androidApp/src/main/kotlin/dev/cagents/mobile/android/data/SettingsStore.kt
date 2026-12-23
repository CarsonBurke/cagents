package dev.cagents.mobile.android.data

import android.content.Context
import android.content.SharedPreferences
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** The saved [Computers]. */
class SettingsStore(context: Context) {
    private val prefs = context.getSharedPreferences("connection", Context.MODE_PRIVATE)
    private val _computers = MutableStateFlow(read())
    val computers: StateFlow<Computers> = _computers.asStateFlow()

    /** The computer Projects and Work show; incomplete before any is set up. */
    val settings: StateFlow<ConnectionSettings> get() = _settings
    private val _settings = MutableStateFlow(_computers.value.current ?: ConnectionSettings())

    private fun read(): Computers {
        val stored = prefs.getString(COMPUTERS, null) ?: return Computers.before(readOne())
        Computers.of(stored)?.let { return it }
        // The one that showed is still readable; the list stays aside rather than being written over.
        prefs.edit().putString(UNREADABLE, stored).apply()
        return Computers.before(readOne())
    }

    /** The one computer, as kept before there could be several. */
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
        prefs.edit().putString(COMPUTERS, next.stored()).keepOne(next.current).apply()
        _computers.value = next
        _settings.value = next.current ?: ConnectionSettings()
    }

    /** Keeps the one that shows as an earlier version of the app reads it, for someone who goes back to that. */
    private fun SharedPreferences.Editor.keepOne(current: ConnectionSettings?): SharedPreferences.Editor {
        val one = current ?: ConnectionSettings()
        return putString("hosts", one.hosts.joinToString("\n"))
            .putString("host", one.host)
            .putInt("port", one.port)
            .putString("user", one.user)
            .putString("command", one.command)
            .putString("name", one.name)
    }

    private companion object {
        const val COMPUTERS = "computers"
        const val UNREADABLE = "computers.unreadable"
    }
}
