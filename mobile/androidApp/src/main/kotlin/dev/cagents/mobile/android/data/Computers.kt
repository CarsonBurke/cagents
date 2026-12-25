package dev.cagents.mobile.android.data

import kotlinx.coroutines.flow.StateFlow
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

/**
 * The computers this phone follows, in the order they were added, and the
 * one Projects and Work show. A computer is known by its
 * [ConnectionSettings.key], which follows its host key rather than its name
 * or addresses, so what the phone keeps for it stays with it, and only it.
 */
data class Computers(
    val all: List<ConnectionSettings> = emptyList(),
    private val chosen: String? = null,
    /** The host keys of computers the person removed or replaced, which no other computer brings back. */
    val removed: Set<String> = emptySet(),
) {
    /** The computer Projects and Work show; null before any is set up. */
    val current: ConnectionSettings? get() = all.firstOrNull { it.key == chosen } ?: all.firstOrNull()

    /**
     * What to call each, by its [ConnectionSettings.computerId]. Those with
     * the same name say where they are too, or as whom.
     */
    val names: Map<String, String> by lazy {
        fun told(by: (ConnectionSettings) -> String) = all.groupBy(by).filterValues { it.size == 1 }.keys
        val named = told { it.label }
        val placed = told { "${it.label}\u0000${it.host}" }
        all.associate { one ->
            one.computerId to when {
                one.label in named -> one.label
                "${one.label}\u0000${one.host}" in placed -> "${one.label} (${one.host})"
                else -> "${one.label} (${one.user}@${one.host}, ${one.hostKeys.values.firstOrNull()?.removePrefix("SHA256:")?.take(4) ?: one.port})"
            }
        }
    }

    fun byKey(key: String): ConnectionSettings? = all.firstOrNull { it.key == key }

    fun byId(computerId: String): ConnectionSettings? = all.firstOrNull { it.computerId == computerId }

    /** Shows the computer called [key], if it is one of these. */
    fun choosing(key: String): Computers = if (all.any { it.key == key }) copy(chosen = key) else this

    /**
     * Adds [settings], and shows it if asked to [show]. In place of [known], one of these, it
     * keeps its place, and everything kept for it as long as it is still the
     * same account and command on it. Whether another address is the same
     * computer shows once it presents its host key; see [trusting]. With no
     * key ever known, that couldn't show, so it is another.
     */
    fun saving(settings: ConnectionSettings, known: ConnectionSettings? = null, show: Boolean = true): Computers {
        val clean = settings.cleaned()
        val before = known?.let { old -> all.firstOrNull { it.key == old.key } }
        val same = before != null && before.user == clean.user && before.command == clean.command && when {
            before.hostKeys.isEmpty() -> before.reach == clean.reach
            else -> clean.hostKeys.all { (type, key) -> before.hostKeys[type] == key }
        }
        val hostKeys = if (same || clean.hostKeys.isEmpty()) before?.hostKeys.orEmpty() + clean.hostKeys else clean.hostKeys
        val saved = clean.copy(
            key = if (same) before.key else unusedKey(clean.copy(hostKeys = hostKeys)),
            hostKeys = hostKeys,
            ownPins = if (same) before.ownPins else true,
            byCode = clean.byCode || (same && before.byCode),
        )
        return putting(saved, before?.key, show)
    }

    /**
     * The person trusts the host key [fingerprint] of [type] for the
     * computer [key]. One known by any other key is another computer now, so
     * nothing written for the old one can reach it. That holds for a key of a
     * type not seen before too: it says nothing of whose it is, and the
     * computer is asked for the keys it is known by first.
     *
     * When it is the [twin] of another of these, one never connected to
     * before only says where else that one is reached. A known one stays as
     * it is: what was written for it isn't the other's.
     */
    fun trusting(key: String, type: String, fingerprint: String): Computers {
        val before = all.firstOrNull { it.key == key } ?: return this
        if (before.hostKeys[type] == fingerprint) return this
        twin(before, type, fingerprint)?.let { twin ->
            if (before.hostKeys.isNotEmpty()) return this
            val hosts = if (twin.port == before.port) (before.hosts + twin.hosts).distinct() else before.hosts
            return removing(key).putting(twin.copy(hosts = hosts, port = before.port), twin.key, show = chosen == key)
        }
        if (before.hostKeys.isEmpty()) return putting(before.copy(hostKeys = mapOf(type to fingerprint), byCode = false), key, show = false)
        val other = before.copy(hostKeys = mapOf(type to fingerprint), ownPins = true, byCode = false)
        return putting(other.copy(key = unusedKey(other)), key, show = false)
    }

    /** Another of these that is [one]'s account and command on the computer whose host key of [type] is [fingerprint]. */
    fun twin(one: ConnectionSettings, type: String, fingerprint: String): ConnectionSettings? = all.firstOrNull {
        it.key != one.key && it.hostKeys[type] == fingerprint && it.user == one.user && it.command == one.command
    }

    /** [saved] in place of the one at [key], or after the rest. */
    private fun putting(saved: ConnectionSettings, key: String?, show: Boolean = true) = becoming(
        if (key == null) all + saved else all.map { if (it.key == key) saved else it },
        if (show || (key != null && chosen == key)) saved.key else chosen,
    )

    /** [next] in place of [all], keeping in [removed] the host keys no longer among them. */
    private fun becoming(next: List<ConnectionSettings>, chosen: String?): Computers {
        fun keys(of: List<ConnectionSettings>) = of.flatMap { it.hostKeys.values }.toSet()
        return Computers(next, chosen, removed + keys(all) - keys(next))
    }

    /** Named by the host key and account, or, before a key is known, by how it is reached. */
    private fun unusedKey(settings: ConnectionSettings): String {
        val identity = settings.hostKeys.entries.minByOrNull { it.key }
            ?.let { listOf(it.key, it.value, settings.user, settings.command).joinToString("\u0000") }
            ?: settings.reach
        return generateSequence(0) { it + 1 }
            .map { if (it == 0) identity else "$identity\u0000$it" }
            .first { candidate -> all.none { it.key == candidate } }
    }

    /** Calls the computer [key] [name], or, when that is blank, leaves its name. */
    fun naming(key: String, name: String): Computers {
        val clean = name.trim().ifEmpty { return this }
        return copy(all = all.map { if (it.key == key) it.copy(name = clean) else it })
    }

    /** The computer [key] answered at [host], one of its addresses. */
    fun reaching(key: String, host: String): Computers =
        copy(all = all.map { if (it.key == key && host in it.hosts) it.copy(reachedAt = host) else it })

    /** Without the computer [key]; the first of the rest shows in its place. */
    fun removing(key: String): Computers = becoming(all.filter { it.key != key }, chosen.takeIf { it != key })

    fun stored(): String = json.encodeToString(Stored(all.map(::StoredComputer), current?.key, removed))

    @Serializable
    private class Stored(val computers: List<StoredComputer>, val current: String? = null, val removed: Set<String> = emptySet())

    @Serializable
    private class StoredComputer(
        val key: String,
        val hosts: List<String>,
        val port: Int = 22,
        val user: String,
        val command: String = ConnectionSettings.DEFAULT_COMMAND,
        val name: String = "",
        val hostKeys: Map<String, String> = emptyMap(),
        val ownPins: Boolean = true,
        val paired: Boolean? = null,
        val byCode: Boolean? = null,
        val reachedAt: String = "",
    ) {
        constructor(saved: ConnectionSettings) :
            this(
                saved.key, saved.hosts, saved.port, saved.user, saved.command, saved.name, saved.hostKeys, saved.ownPins, saved.paired,
                saved.byCode, saved.reachedAt,
            )

        fun settings(): ConnectionSettings {
            val paired = paired ?: name.isNotEmpty()
            // Before computers introduced others, a code was the only way to be paired.
            return ConnectionSettings(hosts, port, user, command, name, key, hostKeys, ownPins, paired, byCode ?: paired, reachedAt)
        }
    }

    companion object {
        // Every field is written, so a default changed later doesn't change what was saved.
        private val json = Json { ignoreUnknownKeys = true; encodeDefaults = true }

        /** What [stored] wrote; null when it can't be read. */
        fun of(stored: String): Computers? = runCatching { json.decodeFromString<Stored>(stored) }.getOrNull()?.let { read ->
            Computers(read.computers.map { it.settings() }.filter { it.key.isNotEmpty() }.distinctBy { it.key }, read.current, read.removed)
        }

        /**
         * The one computer an app from before there could be several was
         * paired with, under the names everything was already kept under,
         * with the host keys [trusted] at its addresses.
         */
        fun before(one: ConnectionSettings, trusted: (hostKeyId: String) -> Pair<String, String>?): Computers {
            if (!one.isComplete) return Computers()
            // Its first address's key of a type counts, should an address have been another computer's.
            val keys = one.hostKeyIds.mapNotNull(trusted).asReversed().toMap()
            return Computers(listOf(one.copy(key = one.reach, hostKeys = keys, ownPins = false, byCode = one.paired)))
        }
    }
}

/** The computers as they are saved. */
interface SavedComputers {
    val computers: StateFlow<Computers>

    fun update(change: (Computers) -> Computers)
}

/** These settings without what typing leaves around them. */
fun ConnectionSettings.cleaned(): ConnectionSettings = copy(
    hosts = hosts.map(String::trim).filter(String::isNotEmpty).distinct(),
    user = user.trim(),
    command = command.trim().ifEmpty { ConnectionSettings.DEFAULT_COMMAND },
    name = name.trim(),
)
