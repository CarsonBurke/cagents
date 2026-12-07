package dev.cagents.mobile.android.data

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.security.MessageDigest

/** Where the computer is and how to start the bridge there. */
data class ConnectionSettings(
    /**
     * The computer's addresses, in the order to try them. A pairing code
     * gives its Tailscale name and address first, then local ones.
     */
    val hosts: List<String> = emptyList(),
    val port: Int = 22,
    val user: String = "",
    /**
     * The remote command. A key restricted with `command=` in
     * authorized_keys runs that command whatever this says.
     */
    val command: String = DEFAULT_COMMAND,
    /** What to call the computer, from its pairing code; empty when set up by hand. */
    val name: String = "",
) {
    /** The preferred address. */
    val host: String get() = hosts.firstOrNull().orEmpty()

    /** How to refer to the computer. */
    val label: String get() = name.ifBlank { host }

    val isComplete: Boolean get() = hosts.isNotEmpty() && user.isNotBlank() && port in 1..65535

    /** Which pinned host key applies to [host]. */
    fun hostKeyId(host: String): String = "${host.trim().lowercase()}:$port"

    val hostKeyIds: List<String> get() = hosts.map(::hostKeyId)

    /**
     * Whether [other] reaches the same computer, the same way: what it
     * sends belongs to both. Trying the same addresses in another order,
     * or renaming it, doesn't make it another computer.
     */
    fun sameComputer(other: ConnectionSettings): Boolean = computer == other.computer

    /** Which computer and account these settings reach, whatever order its addresses are in. */
    val computer: String get() = (hostKeyIds.distinct().sorted() + user + command).joinToString("\u0000")

    /** [computer] as a short name that fits in a notification tag, a link or a push registration. */
    val computerId: String get() = idOf(computer)

    companion object {
        const val DEFAULT_COMMAND = "cagents daemon bridge --mobile"

        /** A hash of [computer], a [ConnectionSettings.computer]. */
        fun idOf(computer: String): String = MessageDigest.getInstance("SHA-256")
            .digest(computer.toByteArray())
            .joinToString("") { "%02x".format(it) }
            .take(32)

        /**
         * The addresses as saved: [hosts], one per line, or, from before
         * there could be several, the single [host].
         */
        fun storedHosts(hosts: String?, host: String?): List<String> =
            (hosts ?: host).orEmpty().lines().map(String::trim).filter(String::isNotEmpty)

        /** Addresses as typed: separated by commas or spaces. */
        fun parseHosts(text: String): List<String> =
            text.split(',', ' ', '\n').map(String::trim).filter(String::isNotEmpty).distinct()
    }
}

class SettingsStore(context: Context) {
    private val prefs = context.getSharedPreferences("connection", Context.MODE_PRIVATE)
    private val _settings = MutableStateFlow(read())
    val settings: StateFlow<ConnectionSettings> = _settings.asStateFlow()

    private fun read() = ConnectionSettings(
        // "host" alone is how settings were kept before there could be several.
        hosts = ConnectionSettings.storedHosts(prefs.getString("hosts", null), prefs.getString("host", null)),
        port = prefs.getInt("port", 22),
        user = prefs.getString("user", "").orEmpty(),
        command = prefs.getString("command", null) ?: ConnectionSettings.DEFAULT_COMMAND,
        name = prefs.getString("name", "").orEmpty(),
    )

    fun save(settings: ConnectionSettings) {
        val clean = settings.copy(
            hosts = settings.hosts.map(String::trim).filter(String::isNotEmpty).distinct(),
            user = settings.user.trim(),
            command = settings.command.trim().ifEmpty { ConnectionSettings.DEFAULT_COMMAND },
            name = settings.name.trim(),
        )
        prefs.edit()
            .putString("hosts", clean.hosts.joinToString("\n"))
            .putString("host", clean.host)
            .putInt("port", clean.port)
            .putString("user", clean.user)
            .putString("command", clean.command)
            .putString("name", clean.name)
            .apply()
        _settings.value = clean
    }
}
