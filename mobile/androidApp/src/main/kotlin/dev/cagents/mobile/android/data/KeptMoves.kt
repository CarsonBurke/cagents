package dev.cagents.mobile.android.data

import dev.cagents.mobile.client.SessionMoves
import kotlinx.serialization.json.Json

/**
 * Which session each moved one went on as, for each computer, kept across
 * launches: a screen, draft or message of the old one still finds it.
 */
class KeptMoves(private val store: TextStore) {
    private val json = Json { ignoreUnknownKeys = true }

    private fun keyOf(computer: String) = "moves/" + ConnectionSettings.idOf(computer)

    /** What was known of [computer]'s sessions when the app last ran. */
    fun of(computer: String): SessionMoves.Kept =
        store.read(keyOf(computer))?.let { runCatching { json.decodeFromString<SessionMoves.Kept>(it) }.getOrNull() } ?: SessionMoves.Kept()

    fun keep(computer: String, kept: SessionMoves.Kept) = store.write(keyOf(computer), json.encodeToString(kept))
}
