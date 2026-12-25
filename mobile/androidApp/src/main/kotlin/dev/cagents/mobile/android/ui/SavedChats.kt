package dev.cagents.mobile.android.ui

import androidx.compose.runtime.saveable.Saver
import dev.cagents.mobile.client.HistoryResults
import dev.cagents.mobile.protocol.SavedConversation
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

/** A saved chat, and the computer that keeps it. */
@Serializable
internal data class SavedChat(val computer: String, val chat: SavedConversation) {
    val key: String get() = "$computer/${chat.id}"

    companion object {
        val Saver: Saver<SavedChat?, String> = Saver(
            save = { chosen -> chosen?.let { Json.encodeToString(serializer(), it) }.orEmpty() },
            restore = { text -> text.ifEmpty { null }?.let { Json.decodeFromString(serializer(), it) } },
        )
    }
}

/** Every computer's saved chats as one list: each computer's in the order it gave, and among them the newest first. */
internal data class SavedChats(
    val chats: List<SavedChat>,
    /**
     * The computer whose next page the list waits for to go on, as its chats
     * may be newer than any that follow. What was listed before its search was
     * asked again stays listed meanwhile.
     */
    val waitsFor: String?,
) {
    companion object {
        fun of(found: List<Pair<String, HistoryResults>>): SavedChats {
            val left = found.map { (computer, results) -> Triple(computer, results, ArrayDeque(results.conversations)) }
            val chats = ArrayList<SavedChat>()
            while (true) {
                // One whose next page failed says so, and holds nothing up.
                val waiting = left.filter { (_, results, rest) -> rest.isEmpty() && results.more && results.failure == null }
                val reached = waiting.maxOfOrNull { (_, results) -> results.reached ?: Long.MAX_VALUE }
                val (computer, _, rest) = left
                    // A search's best matches come first, so one listed before can follow an older one.
                    .filter { (_, _, ahead) -> ahead.isNotEmpty() && (reached == null || ahead.any { it.updatedAt >= reached }) }
                    .maxByOrNull { it.third.first().updatedAt }
                    ?: return SavedChats(chats, waiting.firstOrNull()?.first)
                chats += SavedChat(computer, rest.removeFirst())
            }
        }
    }
}
