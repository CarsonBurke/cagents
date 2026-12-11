package dev.cagents.mobile.android.data

import android.content.SharedPreferences
import dev.cagents.mobile.client.StartMemory
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json

/**
 * What each New channel or New tab sheet's start holds, by the sheet's ID,
 * written to disk before each request it is for. A sheet's saved state is
 * taken only as the app leaves the screen, so a start that carries on in
 * the background would otherwise come back without the IDs it sent, and a
 * retry could make a second channel or agent.
 */
class StartsUnderWay(private val prefs: SharedPreferences, private val now: () -> Long = System::currentTimeMillis) {
    @Serializable
    private data class Kept(val memory: String, val error: String? = null, val at: Long)

    private val json = Json { ignoreUnknownKeys = true }

    init {
        // A sheet the app never came back to, as when it was swiped away.
        val stale = prefs.all.filter { (_, value) -> (value as? String)?.let(::decode)?.let { now() - it.at > MAX_AGE_MS } ?: true }
        if (stale.isNotEmpty()) prefs.edit().apply { stale.keys.forEach(::remove) }.apply()
    }

    /** What [sheet] kept, with the error it last showed. */
    fun read(sheet: String): Pair<StartMemory, String?>? =
        prefs.getString(sheet, null)?.let(::decode)?.let { kept -> StartMemory.decode(kept.memory)?.let { it to kept.error } }

    /** Keeps [memory] and [error] for [sheet], on disk before it returns. */
    suspend fun write(sheet: String, memory: StartMemory, error: String?) {
        val text = json.encodeToString(Kept.serializer(), Kept(memory.encode(), error, now()))
        withContext(Dispatchers.IO) { prefs.edit().putString(sheet, text).commit() }
    }

    fun forget(sheet: String) {
        prefs.edit().remove(sheet).apply()
    }

    private fun decode(text: String): Kept? = try {
        json.decodeFromString(Kept.serializer(), text)
    } catch (_: SerializationException) {
        null
    } catch (_: IllegalArgumentException) {
        null
    }

    private companion object {
        const val MAX_AGE_MS = 7L * 24 * 60 * 60 * 1000
    }
}
