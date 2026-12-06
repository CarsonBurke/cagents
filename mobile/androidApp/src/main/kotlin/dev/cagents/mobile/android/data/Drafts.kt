package dev.cagents.mobile.android.data

import dev.cagents.mobile.protocol.ImageAttachment
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import java.io.File
import java.security.MessageDigest
import kotlin.time.Duration
import kotlin.time.Duration.Companion.days

/** What the person was writing to a conversation and hasn't sent. */
data class Draft(val text: String = "", val image: ImageAttachment? = null) {
    val isEmpty: Boolean get() = text.isEmpty() && image == null
}

/**
 * Drafts kept on disk, one file per conversation, so leaving a
 * conversation, or Android ending the app meanwhile, loses nothing. Only
 * the [limit] most recently written are kept, and none older than [maxAge];
 * a photo makes a draft up to about 700 KB. Blocking: call it off the main
 * thread. Safe to call from any thread.
 */
class DraftStore(
    private val dir: File,
    private val limit: Int = 20,
    private val maxAge: Duration = 30.days,
    private val now: () -> Long = System::currentTimeMillis,
) {
    @Serializable
    private class Stored(val session: String, val text: String, val imageName: String? = null, val imagePng: String? = null)

    private val json = Json { ignoreUnknownKeys = true }

    /** The draft for [session], or null when there is none or it can't be read. */
    @Synchronized
    fun load(session: String): Draft? {
        val file = fileFor(session)
        val stored = runCatching { json.decodeFromString<Stored>(file.readText()) }.getOrNull() ?: return null
        if (stored.session != session || now() - file.lastModified() > maxAge.inWholeMilliseconds) return null
        val image = if (stored.imageName != null && stored.imagePng != null) ImageAttachment(stored.imageName, stored.imagePng) else null
        return Draft(stored.text, image).takeUnless { it.isEmpty }
    }

    /** Keeps [draft] for [session], or forgets the one kept when it is empty, as once it is sent. */
    @Synchronized
    fun save(session: String, draft: Draft) {
        val file = fileFor(session)
        if (draft.isEmpty) {
            file.delete()
            return
        }
        dir.mkdirs()
        val stored = Stored(session, draft.text, draft.image?.name, draft.image?.pngBase64)
        // Written whole, then moved into place, so a draft is never half written.
        val partial = File(dir, file.name + ".partial")
        partial.writeText(json.encodeToString(stored))
        partial.setLastModified(now())
        if (!partial.renameTo(file)) {
            partial.delete()
            return
        }
        prune()
    }

    /** Forgets every draft, such as when the phone is set up for another computer. */
    @Synchronized
    fun clear() {
        dir.listFiles()?.forEach { it.delete() }
    }

    private fun prune() {
        val oldest = now() - maxAge.inWholeMilliseconds
        val files = dir.listFiles { file -> file.name.endsWith(SUFFIX) }.orEmpty().sortedByDescending { it.lastModified() }
        files.forEachIndexed { i, file -> if (i >= limit || file.lastModified() < oldest) file.delete() }
    }

    /** A file name for [session], whatever characters its ID holds. */
    private fun fileFor(session: String): File {
        val digest = MessageDigest.getInstance("SHA-256").digest(session.toByteArray())
        return File(dir, digest.joinToString("") { "%02x".format(it) }.take(32) + SUFFIX)
    }

    private companion object {
        const val SUFFIX = ".json"
    }
}
