package dev.cagents.mobile.android.data

import android.content.SharedPreferences
import dev.cagents.mobile.client.StartMemory
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json

/** Where [StartsUnderWay] keeps its entries. */
interface StartStore {
    fun all(): Map<String, String>

    /** Keeps [value] for [key], on disk before it returns. */
    fun write(key: String, value: String)
    fun remove(keys: Collection<String>)
}

/** A [StartStore] in [prefs]. */
class PreferencesStartStore(private val prefs: SharedPreferences) : StartStore {
    override fun all(): Map<String, String> = prefs.all.mapValues { (_, value) -> value as? String ?: "" }

    override fun write(key: String, value: String) {
        prefs.edit().putString(key, value).commit()
    }

    override fun remove(keys: Collection<String>) = prefs.edit().apply { keys.forEach(::remove) }.apply()
}

/** What a start held when it was last kept, and the error it showed. */
data class KeptStart(val memory: StartMemory, val error: String? = null)

/**
 * What each New chat sheet's start holds, by the sheet's ID, written to disk
 * before each request it is for. A sheet's saved state is taken only as the
 * app leaves the screen, so a start that carries on in the background would
 * otherwise come back without the IDs it sent, and a retry could make a
 * second channel or agent.
 *
 * Each also says which draft its first message was: a sheet the app never
 * came back to, as when it was swiped away mid-start, leaves both, and the
 * next sheet to show that draft carries on with its start.
 */
class StartsUnderWay(private val store: StartStore, private val now: () -> Long = System::currentTimeMillis) {
    @Serializable
    private data class Kept(val memory: String, val error: String? = null, val at: Long, val draft: String? = null)

    private val json = Json { ignoreUnknownKeys = true }

    init {
        val stale = store.all().filterValues { text -> decode(text)?.let { now() - it.at > MAX_AGE_MS } ?: true }
        if (stale.isNotEmpty()) store.remove(stale.keys)
    }

    /** What [sheet] kept. */
    fun read(sheet: String): KeptStart? = store.all()[sheet]?.let(::decode)?.start()

    /**
     * What the last sheet to send [draft] left when the app was ended under
     * it, which from now on is [sheet]'s: a start that may have made
     * something, or one that succeeded and was never shown. Null when none
     * did. The sheets in [open] still hold theirs.
     */
    fun takeOver(draft: String, sheet: String, open: Set<String> = emptySet()): KeptStart? {
        val left = store.all().mapNotNull { (key, text) ->
            decode(text)?.takeIf { it.draft == draft && key != sheet && key !in open }?.let { key to it }
        }
        if (left.isEmpty()) return null
        val last = left.map { it.second }.sortedByDescending { it.at }
            .firstOrNull { kept -> kept.start()?.memory?.let { it.placeFixed || it.agentFixed || it.started != null } == true }
        if (last != null) store.write(sheet, json.encodeToString(Kept.serializer(), last))
        store.remove(left.map { it.first })
        return last?.start()
    }

    /** Keeps [memory] and [error] for [sheet], whose first message is [draft], on disk before it returns. */
    suspend fun write(sheet: String, draft: String, memory: StartMemory, error: String?) {
        val text = json.encodeToString(Kept.serializer(), Kept(memory.encode(), error, now(), draft))
        withContext(Dispatchers.IO) { store.write(sheet, text) }
    }

    fun forget(sheet: String) = store.remove(listOf(sheet))

    /** Forgets what was kept for the computer called [computerId], whose drafts [draftKey] names. */
    fun forgetAll(computerId: String) =
        store.remove(store.all().filterValues { decode(it)?.draft?.startsWith(draftKey(computerId, "")) == true }.keys)

    private fun Kept.start(): KeptStart? = StartMemory.decode(memory)?.let { KeptStart(it, error) }

    private fun decode(text: String): Kept? = try {
        json.decodeFromString(Kept.serializer(), text)
    } catch (_: SerializationException) {
        null
    } catch (_: IllegalArgumentException) {
        null
    }

    companion object {
        /** Names a first message kept as [draft] for the computer called [computerId]. */
        fun draftKey(computerId: String, draft: String) = "$computerId $draft"

        private const val MAX_AGE_MS = 7L * 24 * 60 * 60 * 1000
    }
}
