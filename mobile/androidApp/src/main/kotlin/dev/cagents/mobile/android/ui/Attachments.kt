package dev.cagents.mobile.android.ui

import android.content.Context
import android.net.Uri
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftFile
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.FileNotKept
import dev.cagents.mobile.client.OutgoingFile
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.MAX_STAGED_BYTES
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILES
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILE_BYTES
import dev.cagents.mobile.protocol.MAX_UPLOAD_IMAGES
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

/**
 * The photos and files going with a message being written, to a
 * conversation or a new chat, and those still being read off the phone.
 * What the person adds waits until the draft kept before is [restored].
 */
@Stable
internal class Attachments(private val drafts: Drafts, private val scope: CoroutineScope, private val restored: () -> Boolean) {
    /** The photos, in the order they were added. */
    var images by mutableStateOf<List<ImageAttachment>>(emptyList())
        private set

    /** The files, in the order they were added. */
    var files by mutableStateOf<List<DraftFile>>(emptyList())
        private set

    val isEmpty: Boolean get() = images.isEmpty() && files.isEmpty()

    /** Whether any is still being read, so the message can't go yet. */
    val reading: Boolean get() = preparing > 0 || preparingFiles > 0

    /** The files as a message sends them. */
    val outgoing: List<OutgoingFile> get() = files.map(drafts::outgoing)

    /** Puts back what [kept] had, as it is read from the phone. */
    fun restore(kept: Draft) {
        if (images.isEmpty()) images = kept.images
        if (files.isEmpty()) files = kept.files
    }

    /**
     * Adds what [others] has, all of it or, saying why, none where that is
     * more than goes with one message.
     */
    fun takeFrom(others: Attachments): Boolean {
        error = when {
            images.size + others.images.size > MAX_UPLOAD_IMAGES -> photoLimitNote(MAX_UPLOAD_IMAGES)
            files.size + others.files.size > MAX_UPLOAD_FILES -> fileLimitNote
            else -> (files + others.files).sumOf { it.size }.takeIf { it > MAX_STAGED_BYTES }?.let { tooLarge("What was added", 0, it) }
        }
        if (error != null) return false
        images = images + others.images
        files = files + others.files
        return true
    }

    /** Photos that came back to the box while others were being made ready, which don't take their place. */
    private var returned = emptyList<ImageAttachment>()

    /** Has just what [draft] has, as a message leaves the box or comes back to it. */
    fun replace(draft: Draft) {
        if (preparing > 0) returned = returned + draft.images.filter { image -> images.none { it === image } }
        images = draft.images
        files = draft.files
    }

    fun clear() {
        images = emptyList()
        files = emptyList()
    }

    /** Says [why] something doesn't go, by the message. */
    fun say(why: String) {
        error = why
    }

    /** How many photos are being made ready to send, and why the last photo or file couldn't be. */
    var preparing by mutableIntStateOf(0)
        private set
    var error by mutableStateOf<String?>(null)
        private set

    /**
     * Adds the photos at [uris] to the draft, each scaled and encoded to
     * send, in order, as many as fit in one message of at most [limit]. Where
     * only one fits, a new one takes the place of the one there. [done] runs
     * for each once it has been read, as to delete a photo the camera wrote.
     */
    fun addPhotos(context: Context, uris: List<Uri>, limit: Int, done: (Uri) -> Unit = {}) {
        val app = context.applicationContext
        addPhotos(uris, limit, done) { prepareImage(app, it) }
    }

    /** Adds the photos at [uris] as [read] makes each ready; see the other [addPhotos]. */
    internal fun <T> addPhotos(uris: List<T>, limit: Int, done: (T) -> Unit, read: suspend (T) -> ImageAttachment) {
        if (uris.isEmpty()) return
        error = null
        if (preparing == 0) returned = emptyList()
        // Held as being made ready until the kept draft is back, which a photo
        // from a camera that outlived the app can arrive before.
        preparing += uris.size
        scope.launch {
            snapshotFlow(restored).first { it }
            val replacing = limit == 1
            val room = if (replacing) 1 else (limit - images.size - (preparing - uris.size)).coerceAtLeast(0)
            val taken = uris.take(room)
            preparing -= uris.size - taken.size
            uris.drop(room).forEach(done)
            if (taken.size < uris.size) error = photoLimitNote(limit)
            // One at a time: each decodes a photo of up to 24 MB.
            for (uri in taken) {
                try {
                    val image = read(uri)
                    images = images.filter { kept -> !replacing || returned.any { it === kept } } + image
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    error = "Couldn’t prepare this image. Try a smaller photo."
                } finally {
                    preparing--
                    done(uri)
                }
            }
        }
    }

    /** Takes [image] off the draft. */
    fun remove(image: ImageAttachment) {
        images = images.filterNot { it === image }
        error = null
    }

    /** How many files are being read off the phone. */
    var preparingFiles by mutableIntStateOf(0)
        private set
    private val addingFiles = Mutex()

    /**
     * Adds the files at [uris] to the draft, in order, copying each off the
     * main thread, and says of the last that doesn't go why. A picture goes
     * as a photo, as it does on the desktop, while there is room for one of
     * at most [photoLimit], or as a file where it can't be read as one.
     * [left] gets those not added yet when the screen goes first.
     */
    fun addFiles(context: Context, uris: List<Uri>, photoLimit: Int, left: (List<Uri>) -> Unit = {}) {
        if (uris.isEmpty()) return
        val app = context.applicationContext
        error = null
        preparingFiles += uris.size
        scope.launch {
            var waiting = uris.size
            try {
                snapshotFlow(restored).first { it }
                addingFiles.withLock {
                    for (uri in uris) {
                        addFile(app, uri, photoLimit)?.let { error = it }
                        preparingFiles--
                        waiting--
                    }
                }
            } finally {
                preparingFiles -= waiting
                if (waiting > 0) left(uris.takeLast(waiting))
            }
        }
    }

    /** Adds the file at [uri], or answers why it doesn't go. */
    private suspend fun addFile(app: Context, uri: Uri, photoLimit: Int): String? {
        var name = "The file"
        return try {
            val picked = pickedFile(app, uri)
            name = picked.name
            if (picked.image) {
                val photo = try {
                    prepareImage(app, uri)
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    null
                }
                if (photo != null) {
                    if (images.size + preparing >= photoLimit) return photoLimitNote(photoLimit)
                    images = images + photo
                    return null
                }
            }
            if (files.size >= MAX_UPLOAD_FILES) return fileLimitNote
            val others = files.sumOf { it.size }
            picked.size?.let { size -> tooLarge(name, size, others) }?.let { return it }
            // What the app that has it says of its size may be wrong or missing.
            val room = minOf(MAX_UPLOAD_FILE_BYTES, MAX_STAGED_BYTES - others)
            val file = drafts.take(name, room) {
                checkNotNull(app.contentResolver.openInputStream(uri)) { "The app that has the file didn't open it" }
            } ?: return tooLarge(name, room + 1, others)
            if (file.size == 0L) return "$name is empty."
            files = files + file
            null
        } catch (e: CancellationException) {
            throw e
        } catch (_: FileNotKept) {
            "$name couldn’t be kept on this phone, which may be full. Free some space and try again."
        } catch (_: Exception) {
            "$name couldn’t be read. Try choosing it again."
        }
    }

    /** Takes [file] off the draft. */
    fun remove(file: DraftFile) {
        files = files.filterNot { it.id == file.id }
        error = null
    }

    /** Forgets why the last photo or file couldn't be added. */
    fun dismissError() {
        error = null
    }
}

/** Why a photo was left out: only [limit] go with one message. */
internal fun photoLimitNote(limit: Int): String =
    if (limit == 1) "One photo goes with a message here." else "Up to $limit photos go with one message."
