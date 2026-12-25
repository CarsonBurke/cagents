package dev.cagents.mobile.android.data

import dev.cagents.mobile.protocol.ImageAttachment
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json
import java.security.MessageDigest

/** A message the person sent, kept until what became of it is known. */
@Serializable
data class SentMessage(
    /** A UUID the computer delivers it at most once under. */
    val key: String,
    val computer: String,
    val session: String,
    /** What the chat was called. */
    val chat: String,
    val text: String,
    /** The digest of each photo that went with it, as [photoDigest] gives it. */
    val photos: List<String> = emptyList(),
    val files: List<DraftFile> = emptyList(),
    val at: Long = 0,
    /** Set right before the message itself goes. Until then, as while its files do, it certainly hasn't been sent. */
    val handed: Handed? = null,
    /** Whether the person has been told, on opening the app, that it may not have arrived. */
    val told: Boolean = false,
) {
    /**
     * This message as [draft] still begins with it, whatever was written
     * since; null when it doesn't. Digests its photos: call it off the main
     * thread.
     */
    fun partOf(draft: Draft): Draft? = Draft(text, draft.images.take(photos.size), files = files)
        .takeIf { draft.after(it) != null && it.images.map(::photoDigest) == photos }
}

/** Tells [photo] from any other. */
fun photoDigest(photo: ImageAttachment): String = MessageDigest.getInstance("SHA-256")
    .digest(photo.pngBase64.toByteArray())
    .joinToString("") { "%02x".format(it) }

/** A message went to [service], which can say what became of it; null when the computer can't. */
@Serializable
data class Handed(val service: String? = null)

/**
 * The messages being sent, on disk from before the first request for each, so
 * the app can say after Android ended it which didn't arrive or may not have.
 * Changes are written in the order they were asked for.
 */
class SendsUnderWay(
    private val store: StartStore,
    private val scope: CoroutineScope,
    private val now: () -> Long = System::currentTimeMillis,
    private val writer: CoroutineDispatcher = Dispatchers.IO.limitedParallelism(1),
) {
    private val json = Json { ignoreUnknownKeys = true }

    /** Those kept for [computer], oldest first. Old ones, whichever computer's, are forgotten. */
    fun load(computer: String): List<SentMessage> {
        val (kept, stale) = store.all().entries.map { it.key to decode(it.value) }
            .partition { (_, message) -> message != null && now() - message.at <= MAX_AGE_MS }
        if (stale.isNotEmpty()) forget(stale.map { it.first })
        return kept.mapNotNull { it.second }.filter { it.computer == computer }.sortedBy { it.at }
    }

    /** Forgets those to [computer], as once it is removed from the phone. */
    fun forgetAll(computer: String) = forget(load(computer).map { it.key })

    /** Keeps [message], on disk before it returns. */
    suspend fun keep(message: SentMessage) = withContext(writer) { put(message) }

    /** Keeps [message] as it is now, without waiting. */
    fun update(message: SentMessage) {
        scope.launch(writer) { put(message) }
    }

    fun forget(keys: Collection<String>) {
        if (keys.isNotEmpty()) scope.launch(writer) { store.remove(keys) }
    }

    private fun put(message: SentMessage) = store.write(message.key, json.encodeToString(SentMessage.serializer(), message))

    private fun decode(text: String): SentMessage? = try {
        json.decodeFromString(SentMessage.serializer(), text)
    } catch (_: SerializationException) {
        null
    } catch (_: IllegalArgumentException) {
        null
    }

    private companion object {
        const val MAX_AGE_MS = 7L * 24 * 60 * 60 * 1000
    }
}
