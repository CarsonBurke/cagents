package dev.cagents.mobile.android.data

import dev.cagents.mobile.client.OutgoingFile
import dev.cagents.mobile.protocol.ImageAttachment
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.io.RandomAccessFile
import java.security.MessageDigest
import java.util.UUID
import kotlin.time.Duration
import kotlin.time.Duration.Companion.days

/**
 * A file going with a message: the copy the app took when it was picked, as
 * the app that has it may not hand it over again. [id] names the copy.
 */
@Serializable
data class DraftFile(val id: String, val name: String, val size: Long, val sha256: String)

/** The phone couldn't keep a picked file's copy, as when it is full. */
class FileNotKept(cause: IOException?) : IOException("The phone couldn't keep a copy of the file", cause)

/** What the person was writing to a conversation and hasn't sent: its words and the photos and files going with them. */
data class Draft(
    val text: String = "",
    val images: List<ImageAttachment> = emptyList(),
    /** The key it went out under, while nobody has said whether it arrived: it may have. */
    val sentAs: String? = null,
    val files: List<DraftFile> = emptyList(),
) {
    val isEmpty: Boolean get() = text.isEmpty() && images.isEmpty() && files.isEmpty()

    /** This, on its way or sent for nothing, with what was written [since] after it, a blank line between their words. */
    fun followedBy(since: Draft): Draft {
        val words = listOf(text, since.text).filter { it.isNotBlank() }
        return copy(
            text = if (words.size == 2) text.trimEnd() + BETWEEN + since.text else words.firstOrNull() ?: text + since.text,
            images = images + since.images,
            files = files + since.files,
        )
    }

    /** What was written since [sent], as [followedBy] put it after; null when this doesn't begin with [sent]. */
    fun after(sent: Draft): Draft? {
        val before = sent.text.trimEnd() + BETWEEN
        val since = when {
            text.trim() == sent.text.trim() -> ""
            sent.text.isBlank() -> text
            text.startsWith(before) -> text.removePrefix(before)
            else -> return null
        }
        if (sentAs != sent.sentAs || images.take(sent.images.size) != sent.images || files.take(sent.files.size) != sent.files) return null
        return Draft(since, images.drop(sent.images.size), files = files.drop(sent.files.size))
    }

    private companion object {
        const val BETWEEN = "\n\n"
    }
}

/**
 * Drafts kept on disk, one per conversation of one computer, so leaving a
 * conversation, or Android ending the app meanwhile, loses nothing. Only
 * the [limit] most recently written are kept, and none older than [maxAge].
 * Each of a draft's photos, up to about 700 KB, is a file of its own,
 * written only when that photo changes, so saving as the person types stays
 * small. Its other files, up to 32 MB, are copied here once, by
 * [take], and removed once no draft names them.
 * Blocking: call it off the main thread. Safe to call from any thread.
 */
class DraftStore(
    private val dir: File,
    private val limit: Int = 50,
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
        val files: List<DraftFile>? = null,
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
        val files = stored.files.orEmpty().filter { copyOf(it.id).length() == it.size }
        return Draft(stored.text, images, stored.sentAs, files).takeUnless { it.isEmpty }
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
        val before = filesOf(key)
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
        writeWhole(textFile(key), json.encodeToString(Stored(computer, session, draft.text, images = stored, sentAs = draft.sentAs, files = draft.files.ifEmpty { null })))
        release(before)
        prune()
    }

    /** Takes [sent], once that is delivered, off the draft for [session] on [computer] that begins with it. */
    @Synchronized
    fun forget(computer: String, session: String, sent: Draft) {
        save(computer, session, load(computer, session)?.after(sent) ?: return)
    }

    /** Forgets every draft for [computer], as once it is removed from the phone. */
    @Synchronized
    fun forgetAll(computer: String) = of(computer).forEach { forget(it) }

    /** How many drafts are kept for [computer]. */
    @Synchronized
    fun count(computer: String): Int = of(computer).size

    /** The keys of the drafts kept for [computer]. */
    private fun of(computer: String): List<String> = dir.listFiles().orEmpty().filter { it.name.endsWith(TEXT) }
        .filter { file -> runCatching { json.decodeFromString<Stored>(file.readText()) }.getOrNull()?.computer == computer }
        .map { it.name.removeSuffix(TEXT) }

    /**
     * Copies [input], a file called [name], for a draft to keep, without
     * holding it in memory. Null once it proves larger than [limit]; an empty
     * one has a size of 0 and leaves no copy. [active] throws to stop it.
     * Throws [FileNotKept] when the copy can't be written, unlike a file that
     * can't be read.
     */
    fun take(name: String, limit: Long, input: InputStream, active: () -> Unit = {}): DraftFile? {
        dir.mkdirs()
        val id = UUID.randomUUID().toString()
        val partial = File(dir, id + COPYING)
        try {
            val digest = MessageDigest.getInstance("SHA-256")
            var size = 0L
            keeping { FileOutputStream(partial) }.use { out ->
                val buffer = ByteArray(64 * 1024)
                while (true) {
                    active()
                    val read = input.read(buffer)
                    if (read < 0) break
                    size += read
                    if (size > limit) return null
                    digest.update(buffer, 0, read)
                    keeping { out.write(buffer, 0, read) }
                }
                keeping { out.fd.sync() }
            }
            if (size > 0) {
                partial.setLastModified(now())
                if (!partial.renameTo(copyOf(id))) throw FileNotKept(null)
            }
            return DraftFile(id, name, size, hex(digest.digest()))
        } finally {
            partial.delete()
        }
    }

    /** Runs [write], a step of writing a copy. */
    private inline fun <T> keeping(write: () -> T): T = try {
        write()
    } catch (e: IOException) {
        throw FileNotKept(e)
    }

    /** The [count] bytes from [offset] of the copy of [file]; throws when they are no longer there. */
    fun read(file: DraftFile, offset: Long, count: Int): ByteArray = try {
        RandomAccessFile(copyOf(file.id), "r").use { copy ->
            copy.seek(offset)
            ByteArray(count).also { copy.readFully(it) }
        }
    } catch (e: IOException) {
        throw IOException("${file.name} is no longer on this phone. Remove it and attach it again.", e)
    }

    /** The files the draft kept under [key] names. */
    private fun filesOf(key: String): List<String> =
        runCatching { json.decodeFromString<Stored>(textFile(key).readText()) }.getOrNull()?.files.orEmpty().map { it.id }

    /** Every file a kept draft names. */
    private fun named(): Set<String> = dir.listFiles().orEmpty().filter { it.name.endsWith(TEXT) }
        .flatMapTo(HashSet()) { filesOf(it.name.removeSuffix(TEXT)) }

    /** Removes the copies of [files] that no kept draft names any more. */
    private fun release(files: List<String>) {
        if (files.isEmpty()) return
        val kept = named()
        files.filterNot { it in kept }.forEach { copyOf(it).delete() }
    }

    private fun forget(key: String) {
        val files = filesOf(key)
        textFile(key).delete()
        release(files)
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
        // Picked for a draft that never kept them, or being copied when the app ended.
        val stray = files.filter { (it.name.endsWith(COPY) || it.name.endsWith(COPYING)) && it.lastModified() < now() - STRAY.inWholeMilliseconds }
        if (stray.isNotEmpty()) {
            val kept = named()
            stray.filterNot { it.name.removeSuffix(COPY) in kept }.forEach(File::delete)
        }
        files.filter { it.name.endsWith(TEXT) }.sortedByDescending { it.lastModified() }.forEachIndexed { i, file ->
            if (i >= limit || file.lastModified() < oldest) forget(file.name.removeSuffix(TEXT))
        }
    }

    private fun textFile(key: String) = File(dir, key + TEXT)
    private fun copyOf(id: String) = File(dir, id + COPY)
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

    private fun digest(text: String) = hex(MessageDigest.getInstance("SHA-256").digest(text.toByteArray()))

    private fun hex(bytes: ByteArray) = bytes.joinToString("") { "%02x".format(it) }

    private companion object {
        const val TEXT = ".json"
        const val IMAGE = ".image"
        const val PARTIAL = ".partial"
        const val COPY = ".file"
        const val COPYING = ".copying"

        /** How long a file may wait for a draft to name it, which one does as soon as it is written. */
        val STRAY = 1.days
    }
}

/** [sent], the draft of [session] on [computer], reached the computer. */
data class Delivery(val computer: String, val session: String, val sent: Draft)

/**
 * [DraftStore] for the app: reads and writes off the main thread, one at a
 * time in the order they were asked for, on [scope], so leaving a screen
 * doesn't cancel its last write. Only drafts for a computer that is still
 * [known] are written, so a screen open for one just removed can't bring its
 * drafts back after [forgetAll]. A write that fails is [failed], not thrown.
 */
class Drafts(
    private val store: DraftStore,
    private val scope: CoroutineScope,
    private val known: (computer: String) -> Boolean,
    private val writer: CoroutineDispatcher = Dispatchers.IO.limitedParallelism(1),
    private val failed: (Throwable) -> Unit = {},
) {
    suspend fun load(computer: String, session: String): Draft? =
        withContext(writer) { runCatching { store.load(computer, session) }.onFailure(failed).getOrNull() }

    fun save(computer: String, session: String, draft: Draft) = write(computer) { save(computer, session, draft) }

    /** Copies the file [name] that [open] reads for a draft; see [DraftStore.take]. */
    suspend fun take(name: String, limit: Long, open: () -> InputStream): DraftFile? = withContext(Dispatchers.IO) {
        open().use { store.take(name, limit, it) { ensureActive() } }
    }

    /** [file] as a message sends it. */
    fun outgoing(file: DraftFile): OutgoingFile = object : OutgoingFile {
        override val id = file.id
        override val name get() = file.name
        override val size get() = file.size
        override val sha256 get() = file.sha256
        override suspend fun read(offset: Long, count: Int) = withContext(Dispatchers.IO) { store.read(file, offset, count) }
    }

    /** Each draft the computer has had, for every [DraftKeeper] of its conversation. */
    val deliveries: SharedFlow<Delivery> get() = delivered

    private val delivered = MutableSharedFlow<Delivery>(extraBufferCapacity = 16)

    /** Takes [sent] off the draft for [session]: what was written since is kept. */
    fun delivered(computer: String, session: String, sent: Draft) {
        // Also where it went on while the message was on its way.
        for (id in generateSequence(session) { moved[computer to it] }) {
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
        moved -= computer to to
        moved[computer to from] = to
        write(computer) {
            val draft = load(computer, from)
            if (draft != null && draft.sentAs == null && load(computer, to) == null) {
                save(computer, to, draft)
                forget(computer, from, draft)
            }
        }
    }

    /** Where each draft moved from went, by computer and session; used from the main thread. */
    private val moved = HashMap<Pair<String, String>, String>()

    /** Forgets every draft for [computer], which the phone no longer knows. */
    fun forgetAll(computer: String) = write(null) { forgetAll(computer) }

    /** How many messages to [computer]'s agents aren't sent. */
    suspend fun count(computer: String): Int = withContext(writer) { runCatching { store.count(computer) }.onFailure(failed).getOrDefault(0) }

    /** Waits until everything asked for so far is written. */
    suspend fun written() = withContext(writer) {}

    private fun write(computer: String?, change: DraftStore.() -> Unit) {
        scope.launch(writer) {
            if (computer != null && !known(computer)) return@launch
            runCatching { store.change() }.onFailure(failed)
        }
    }
}
