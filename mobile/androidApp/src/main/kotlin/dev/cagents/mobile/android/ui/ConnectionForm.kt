package dev.cagents.mobile.android.ui

import androidx.compose.runtime.saveable.listSaver
import dev.cagents.mobile.android.data.ConnectionSettings

/**
 * What Settings' fields for setting a computer up by hand hold, as edited
 * from [from], what they can say of the connection that was saved when they
 * were filled, and which computer that was.
 */
internal data class ConnectionForm(
    val from: ConnectionSettings,
    val host: String,
    val port: String,
    val user: String,
    val command: String,
    /** Whether the remote command shows. */
    val advanced: Boolean,
) {
    /**
     * These fields while [saved] is still what they were filled from, and
     * [saved]'s own once another connection is saved, such as by pairing:
     * edits to the old one would otherwise save it back.
     */
    fun following(saved: ConnectionSettings): ConnectionForm = if (fieldsOf(saved) == from) this else of(saved)

    /** The connection the fields describe. */
    val draft: ConnectionSettings
        get() {
            val hosts = ConnectionSettings.parseHosts(host)
            return ConnectionSettings(
                hosts = hosts,
                port = port.toIntOrNull() ?: 0,
                user = user.trim(),
                command = command,
                // The paired computer's name goes with its addresses.
                name = if (hosts == from.hosts) from.name else "",
            )
        }

    /** Whether saving would change the connection. */
    val changed: Boolean
        get() = draft.let { it.copy(command = it.command.trim(), key = from.key) } != from

    companion object {
        fun of(saved: ConnectionSettings) = ConnectionForm(
            from = fieldsOf(saved),
            host = saved.hosts.joinToString(", "),
            port = saved.port.toString(),
            user = saved.user,
            command = saved.command,
            advanced = saved.command != ConnectionSettings.DEFAULT_COMMAND,
        )

        /** [saved] without its host keys, which aren't typed and may be learned while the fields are open. */
        private fun fieldsOf(saved: ConnectionSettings) = saved.copy(hostKeys = emptyMap(), ownPins = false)

        val Saver = listSaver<ConnectionForm, Any>(
            save = {
                listOf(
                    it.from.hosts.joinToString("\n"), it.from.port, it.from.user, it.from.command, it.from.name, it.from.key,
                    it.host, it.port, it.user, it.command, it.advanced,
                )
            },
            restore = {
                ConnectionForm(
                    from = ConnectionSettings(
                        hosts = (it[0] as String).split("\n").filter(String::isNotEmpty),
                        port = it[1] as Int,
                        user = it[2] as String,
                        command = it[3] as String,
                        name = it[4] as String,
                        key = it[5] as String,
                    ),
                    host = it[6] as String,
                    port = it[7] as String,
                    user = it[8] as String,
                    command = it[9] as String,
                    advanced = it[10] as Boolean,
                )
            },
        )
    }
}
