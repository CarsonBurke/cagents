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

/** What the person was writing to a conversation and hasn't sent: its words and the photos going with them. */
data class Draft(
    val text: String = "",
    val images: List<ImageAttachment> = emptyList(),
    /** The key it went out under, while nobody has said whether it arrived: it may have. */
    val sentAs: String? = null,
) {
    val isEmpty: Boolean get() = text.isEmpty() && images.isEmpty()
}

/**
 * Drafts kept on disk, one per conversation of one computer, so leaving a
 * conversation, or Android ending the app meanwhile, loses nothing. Only
 * the [limit] most recently written are kept, and none older than [maxAge].
 * Each of a draft's photos, up to about 700 KB, is a file of its own,
 * written only when that photo changes, so saving as the person types stays
 * small.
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
        /** The first photo, as a draft from before several were kept names it. */
        val imageName: String? = null,
        val imageDigest: String? = null,
        val images: List<StoredImage>? = null,
        val sentAs: String? = null,
    ) {
        /** The draft's photos in order, however it was written. */
        fun photos(): List<StoredImage> = images ?: listOfNotNull(imageName?.let { StoredImage(it, imageDigest.orEmpty()) })
    }

    @Serializable
    private class StoredImage(
        val name: String,
        /** A digest of the photo's file, so a photo from another write is never taken for this one's. */
        val digest: String,
    )

    private val json = Json { ignoreUnknownKeys = true }

    /** The digest of the photo each of a draft's files holds, by [photoKey], as far as this store has seen. */
    private val photos = mutableMapOf<String, String>()

    /** The draft for [session] on [computer], or null when there is none or it can't be read. */
    @Synchronized
    fun load(computer: String, session: String): Draft? {
        val key = keyFor(computer, session)
        val file = textFile(key)
        val stored = runCatching { json.decodeFromString<Stored>(file.readText()) }.getOrNull() ?: return null
        if (stored.computer != computer || stored.session != session) return null
        if (now() - file.lastModified() > maxAge.inWholeMilliseconds) return null
        // A photo whose file is gone or was overwritten by another write is left out, not the draft.
        val images = stored.photos().mapIndexedNotNull { index, photo ->
            val content = runCatching { imageFile(key, index).readText() }.getOrNull() ?: return@mapIndexedNotNull null
            val digest = digest(content)
            if (digest != photo.digest) return@mapIndexedNotNull null
            photos[photoKey(key, index)] = digest
            ImageAttachment(photo.name, content)
        }
        return Draft(stored.text, images, stored.sentAs).takeUnless { it.isEmpty }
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
        val stored = draft.images.mapIndexed { index, image ->
            val digest = digest(image.pngBase64)
            val photo = imageFile(key, index)
            if (photos[photoKey(key, index)] != digest || !photo.exists()) {
                writeWhole(photo, image.pngBase64)
                photos[photoKey(key, index)] = digest
            }
            StoredImage(image.name, digest)
        }
        // Photos taken off the end of the draft.
        imageFiles(key).filter { imageIndex(key, it.name)?.let { index -> index >= stored.size } == true }.forEach { file ->
            imageIndex(key, file.name)?.let { photos -= photoKey(key, it) }
            file.delete()
        }
        writeWhole(textFile(key), json.encodeToString(Stored(computer, session, draft.text, images = stored, sentAs = draft.sentAs)))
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
        imageFiles(key).forEach(File::delete)
        photos.keys.removeAll { it.startsWith("$key#") }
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
        files.filter { it.name.endsWith(PARTIAL) || (it.name.endsWith(IMAGE) && ownerOf(it.name) + TEXT !in names) }
            .forEach { it.delete() }
        files.filter { it.name.endsWith(TEXT) }.sortedByDescending { it.lastModified() }.forEachIndexed { i, file ->
            if (i >= limit || file.lastModified() < oldest) forget(file.name.removeSuffix(TEXT))
        }
    }

    private fun textFile(key: String) = File(dir, key + TEXT)
    /** The file of a draft's photo at [index]: the first keeps the name a draft of one photo had. */
    private fun imageFile(key: String, index: Int) = File(dir, if (index == 0) key + IMAGE else "$key.$index$IMAGE")

    private fun imageFiles(key: String) = dir.listFiles().orEmpty().filter { it.name.endsWith(IMAGE) && ownerOf(it.name) == key }

    /** The index of the photo [name] holds for [key], or null when it isn't one of its photos. */
    private fun imageIndex(key: String, name: String): Int? {
        val rest = name.removeSuffix(IMAGE).removePrefix(key)
        return when {
            !name.startsWith(key) -> null
            rest.isEmpty() -> 0
            rest.startsWith('.') -> rest.drop(1).toIntOrNull()
            else -> null
        }
    }

    /** The draft a photo's file belongs to. */
    private fun ownerOf(name: String) = name.removeSuffix(IMAGE).substringBefore('.')

    private fun photoKey(key: String, index: Int) = "$key#$index"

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

/** [sent], the draft of [session] on [computer], reached the computer. */
data class Delivery(val computer: String, val session: String, val sent: Draft)

/**
 * [DraftStore] for the app: reads and writes off the main thread, one at a
 * time in the order they were asked for, on [scope], so leaving a screen
 * doesn't cancel its last write. Only drafts for the [current] computer are
 * written, so a screen still open for the last one can't bring its drafts
 * back after [clear]. A write that fails is [failed], not thrown.
 */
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
        // Also where it went on while the message was on its way.
        for (id in generateSequence(session) { moved[it] }) {
            write(computer) { forget(computer, id, sent) }
            delivered.tryEmit(Delivery(computer, id, sent))
        }
    }

    /**
     * What is kept for [from] is [to]'s draft from now on, as once a saved
     * conversation is open in a session. It stays where it is when [to] has
     * a draft of its own, or when it may have arrived already.
     */
    fun move(computer: String, from: String, to: String) {
        if (from == to) return
        // The newer way holds, and never leads round in a circle.
        moved -= to
        moved[from] = to
        write(computer) {
            val draft = load(computer, from)
            if (draft != null && draft.sentAs == null && load(computer, to) == null) {
                save(computer, to, draft)
                forget(computer, from, draft)
            }
        }
    }

    /** Where each draft moved from went, by session; used from the main thread. */
    private val moved = HashMap<String, String>()

    fun clear() = write(null) { clear() }

    /** Waits until everything asked for so far is written. */
    suspend fun written() = withContext(writer) {}

    private fun write(computer: String?, change: DraftStore.() -> Unit) {
        scope.launch(writer) {
            if (computer != null && computer != current()) return@launch
            runCatching { store.change() }.onFailure(failed)
        }
    }
}
