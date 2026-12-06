package dev.cagents.mobile.android.data

import dev.cagents.mobile.protocol.ImageAttachment
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import java.io.File
import java.io.FileOutputStream
import java.security.MessageDigest
import kotlin.time.Duration
import kotlin.time.Duration.Companion.days

/** What the person was writing to a conversation and hasn't sent. */
data class Draft(val text: String = "", val image: ImageAttachment? = null) {
    val isEmpty: Boolean get() = text.isEmpty() && image == null
}

/**
 * Drafts kept on disk, one per conversation of one computer, so leaving a
 * conversation, or Android ending the app meanwhile, loses nothing. Only
 * the [limit] most recently written are kept, and none older than [maxAge].
 * A draft's photo, up to about 700 KB, is a file of its own, written only
 * when the photo changes, so saving as the person types stays small.
 * Blocking: call it off the main thread. Safe to call from any thread.
 */
class DraftStore(
    private val dir: File,
    private val limit: Int = 20,
    private val maxAge: Duration = 30.days,
    private val now: () -> Long = System::currentTimeMillis,
) {
    @Serializable
    private class Stored(
        val computer: String,
        val session: String,
        val text: String,
        val imageName: String? = null,
        /** A digest of the photo's file, so a photo from another write is never taken for this one's. */
        val imageDigest: String? = null,
    )

    private val json = Json { ignoreUnknownKeys = true }

    /** The digest of the photo each draft's file holds, as far as this store has seen. */
    private val photos = mutableMapOf<String, String>()

    /** The draft for [session] on [computer], or null when there is none or it can't be read. */
    @Synchronized
    fun load(computer: String, session: String): Draft? {
        val key = keyFor(computer, session)
        val file = textFile(key)
        val stored = runCatching { json.decodeFromString<Stored>(file.readText()) }.getOrNull() ?: return null
        if (stored.computer != computer || stored.session != session) return null
        if (now() - file.lastModified() > maxAge.inWholeMilliseconds) return null
        val image = stored.imageName?.let { name ->
            val content = runCatching { imageFile(key).readText() }.getOrNull() ?: return@let null
            val digest = digest(content)
            if (digest != stored.imageDigest) return@let null
            photos[key] = digest
            ImageAttachment(name, content)
        }
        return Draft(stored.text, image).takeUnless { it.isEmpty }
    }

    /** Keeps [draft] for [session] on [computer], or forgets the one kept when it is empty, as once it is sent. */
    @Synchronized
    fun save(computer: String, session: String, draft: Draft) {
        val key = keyFor(computer, session)
        if (draft.isEmpty) {
            forget(key)
            return
        }
        dir.mkdirs()
        val image = draft.image
        val imageDigest = image?.let { digest(it.pngBase64) }
        val photo = imageFile(key)
        when {
            imageDigest == null -> {
                photo.delete()
                photos -= key
            }
            photos[key] != imageDigest || !photo.exists() -> {
                writeWhole(photo, image.pngBase64)
                photos[key] = imageDigest
            }
        }
        writeWhole(textFile(key), json.encodeToString(Stored(computer, session, draft.text, image?.name, imageDigest)))
        prune()
    }

    /** Forgets the draft for [session] on [computer] if it is still [sent], as once that is delivered. */
    @Synchronized
    fun forget(computer: String, session: String, sent: Draft) {
        if (load(computer, session) == sent) forget(keyFor(computer, session))
    }

    /** Forgets every draft, such as when the phone is set up for another computer. */
    @Synchronized
    fun clear() {
        dir.listFiles()?.forEach { it.delete() }
        photos.clear()
    }

    private fun forget(key: String) {
        textFile(key).delete()
        imageFile(key).delete()
        photos -= key
    }

    /** Writes [content] to [file] whole, flushed to the disk, before it takes the old one's place. */
    private fun writeWhole(file: File, content: String) {
        val partial = File(dir, file.name + PARTIAL)
        try {
            FileOutputStream(partial).use { out ->
                out.write(content.toByteArray())
                out.fd.sync()
            }
            partial.setLastModified(now())
            if (!partial.renameTo(file)) error("Couldn't move the draft into place")
        } finally {
            partial.delete()
        }
    }

    private fun prune() {
        val oldest = now() - maxAge.inWholeMilliseconds
        val files = dir.listFiles().orEmpty()
        // Left by a write that never finished, or a photo whose draft is gone.
        val names = files.mapTo(HashSet()) { it.name }
        files.filter { it.name.endsWith(PARTIAL) || (it.name.endsWith(IMAGE) && it.name.removeSuffix(IMAGE) + TEXT !in names) }
            .forEach { it.delete() }
        files.filter { it.name.endsWith(TEXT) }.sortedByDescending { it.lastModified() }.forEachIndexed { i, file ->
            if (i >= limit || file.lastModified() < oldest) forget(file.name.removeSuffix(TEXT))
        }
    }

    private fun textFile(key: String) = File(dir, key + TEXT)
    private fun imageFile(key: String) = File(dir, key + IMAGE)

    /** A file name for [session] on [computer], whatever characters they hold. */
    private fun keyFor(computer: String, session: String) = digest("$computer\u0000$session").take(32)

    private fun digest(text: String) =
        MessageDigest.getInstance("SHA-256").digest(text.toByteArray()).joinToString("") { "%02x".format(it) }

    private companion object {
        const val TEXT = ".json"
        const val IMAGE = ".image"
        const val PARTIAL = ".partial"
    }
}

/**
 * [DraftStore] for the app: reads and writes off the main thread, one at a
 * time in the order they were asked for, on [scope], so leaving a screen
 * doesn't cancel its last write. Only drafts for the [current] computer are
 * written, so a screen still open for the last one can't bring its drafts
 * back after [clear]. A write that fails is [failed], not thrown.
 */
/** [sent], the draft of [session] on [computer], reached the computer. */
data class Delivery(val computer: String, val session: String, val sent: Draft)

class Drafts(
    private val store: DraftStore,
    private val scope: CoroutineScope,
    private val current: () -> String,
    private val writer: CoroutineDispatcher = Dispatchers.IO.limitedParallelism(1),
    private val failed: (Throwable) -> Unit = {},
) {
    suspend fun load(computer: String, session: String): Draft? =
        withContext(writer) { runCatching { store.load(computer, session) }.onFailure(failed).getOrNull() }

    fun save(computer: String, session: String, draft: Draft) = write(computer) { save(computer, session, draft) }

    /** Each draft the computer has had, so a screen open on it since it was sent can let it go too. */
    val deliveries: SharedFlow<Delivery> get() = delivered

    private val delivered = MutableSharedFlow<Delivery>(extraBufferCapacity = 16)

    /** Forgets the draft for [session] if it is still [sent]: one written since is kept. */
    fun delivered(computer: String, session: String, sent: Draft) {
        write(computer) { forget(computer, session, sent) }
        delivered.tryEmit(Delivery(computer, session, sent))
    }

    fun clear() = write(null) { clear() }

    private fun write(computer: String?, change: DraftStore.() -> Unit) {
        scope.launch(writer) {
            if (computer != null && computer != current()) return@launch
            runCatching { store.change() }.onFailure(failed)
        }
    }
}
