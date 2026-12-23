package dev.cagents.mobile.android.data

import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

/**
 * The computers this phone follows, in the order they were added, and the
 * one Projects and Work show. A computer is known by its
 * [ConnectionSettings.key], which stays the same when its addresses or its
 * name change, so what the phone keeps for it stays with it.
 */
data class Computers(val all: List<ConnectionSettings> = emptyList(), private val chosen: String? = null) {
    /** The computer Projects and Work show; null before any is set up. */
    val current: ConnectionSettings? get() = all.firstOrNull { it.key == chosen } ?: all.firstOrNull()

    fun byId(computerId: String): ConnectionSettings? = all.firstOrNull { it.computerId == computerId }

    /** Shows the computer called [key], if it is one of these. */
    fun choosing(key: String): Computers = if (all.any { it.key == key }) copy(chosen = key) else this

    /**
     * Adds [settings] and shows it. In place of [known], one of these, it is
     * the same computer reached another way: it keeps its place and
     * everything kept for it.
     */
    fun saving(settings: ConnectionSettings, known: ConnectionSettings? = null): Computers {
        val clean = settings.cleaned()
        val before = known?.let { old -> all.firstOrNull { it.key == old.key } } ?: all.firstOrNull { it.reach == clean.reach }
        val saved = clean.copy(
            key = before?.key ?: unusedKey(clean.reach),
            ownPins = before?.ownPins ?: true,
        )
        return Computers(if (before == null) all + saved else all.map { if (it.key == before.key) saved else it }, saved.key)
    }

    /** One set up where another computer was first is still another computer. */
    private fun unusedKey(reach: String): String = generateSequence(0) { it + 1 }
        .map { if (it == 0) reach else "$reach\u0000$it" }
        .first { candidate -> all.none { it.key == candidate } }

    /** Calls the computer [key] [name], or, when that is blank, leaves its name. */
    fun naming(key: String, name: String): Computers {
        val clean = name.trim().ifEmpty { return this }
        return copy(all = all.map { if (it.key == key) it.copy(name = clean) else it })
    }

    /** Without the computer [key]; the first of the rest shows in its place. */
    fun removing(key: String): Computers = Computers(all.filter { it.key != key }, chosen.takeIf { it != key })

    fun stored(): String = json.encodeToString(Stored(all.map(::StoredComputer), current?.key))

    @Serializable
    private class Stored(val computers: List<StoredComputer>, val current: String? = null)

    @Serializable
    private class StoredComputer(
        val key: String,
        val hosts: List<String>,
        val port: Int = 22,
        val user: String,
        val command: String = ConnectionSettings.DEFAULT_COMMAND,
        val name: String = "",
        val ownPins: Boolean = true,
    ) {
        constructor(saved: ConnectionSettings) :
            this(saved.key, saved.hosts, saved.port, saved.user, saved.command, saved.name, saved.ownPins)

        fun settings() = ConnectionSettings(hosts, port, user, command, name, key, ownPins)
    }

    companion object {
        // Every field is written, so a default changed later doesn't change what was saved.
        private val json = Json { ignoreUnknownKeys = true; encodeDefaults = true }

        /** What [stored] wrote; null when it can't be read. */
        fun of(stored: String): Computers? = runCatching { json.decodeFromString<Stored>(stored) }.getOrNull()?.let { read ->
            Computers(read.computers.map { it.settings() }.filter { it.key.isNotEmpty() }.distinctBy { it.key }, read.current)
        }

        /**
         * The one computer an app from before there could be several was
         * paired with, under the names everything was already kept under.
         */
        fun before(one: ConnectionSettings): Computers =
            if (one.isComplete) Computers(listOf(one.copy(key = one.reach, ownPins = false))) else Computers()
    }
}

/** These settings without what typing leaves around them. */
fun ConnectionSettings.cleaned(): ConnectionSettings = copy(
    hosts = hosts.map(String::trim).filter(String::isNotEmpty).distinct(),
    user = user.trim(),
    command = command.trim().ifEmpty { ConnectionSettings.DEFAULT_COMMAND },
    name = name.trim(),
)
