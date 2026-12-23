package dev.cagents.mobile.android.ui

import android.content.Context
import android.net.Uri
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.Shared
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftFile
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.FileNotKept
import dev.cagents.mobile.android.data.SentMessage
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.MAX_STAGED_BYTES
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILES
import dev.cagents.mobile.protocol.MAX_UPLOAD_FILE_BYTES
import dev.cagents.mobile.protocol.SendMode
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

/**
 * Follows one conversation from when its screen opens until it leaves the
 * back stack, and holds what the person is writing to it: its words and the
 * photos and files going with them. That draft is kept on the phone, so it is there
 * again after leaving the conversation or Android ending the app.
 */
internal class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel() {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text

    /** The photos going with the next message, in the order they were added. */
    var images by mutableStateOf<List<ImageAttachment>>(emptyList())
        private set

    /** The files going with it, in the order they were added. */
    var files by mutableStateOf<List<DraftFile>>(emptyList())
        private set

    /** Whether a message is on its way, from here or from a screen of this conversation gone since. */
    val sending: Boolean get() = vm.outgoing.sending(session)

    /** How much of the message's files the computer has, from 0 to 1, while they go ahead of the message. */
    val filesSent: Float? get() = vm.outgoing.filesSent(session)

    /** Whether the screen shows, beside the draft, what became of sending it. */
    var tellsOfDraft = false

    private val draft: Draft get() = Draft(text, images, files = files)

    /** Whether [message] is what the person has here to send, unchanged since. */
    suspend fun holds(message: SentMessage): Boolean {
        val draft = this.draft
        return withContext(Dispatchers.Default) { message.isOf(draft) }
    }

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** How it goes on once it ran out of usage. */
    val limitWaits = vm.limitWaits(session)

    /** The computer it was opened on, whose draft this stays even if the phone shows another meanwhile. */
    private val computer = vm.settings.value.computer
    private val keeper = DraftKeeper(vm.drafts, computer, session, viewModelScope)

    private val delivered: (Draft) -> Unit = { takeOff(it) }

    private val keeping: Pair<String, () -> Unit> = session to ::keep

    init {
        vm.openConversation(session)
        vm.outgoing.opened(session, delivered)
        vm.openDrafts += keeping
        // Sent from a screen of this conversation gone since: no longer a draft here either.
        viewModelScope.launch {
            keeper.deliveries.collect { sent -> if (draft == sent) cleared() }
        }
        viewModelScope.launch {
            val kept = keeper.restore()
            if (text.isEmpty()) input = TextFieldValue(kept.text, TextRange(kept.text.length))
            if (images.isEmpty()) images = kept.images
            if (files.isEmpty()) files = kept.files
            restored = true
            snapshotFlow { draft }.collect(keeper::edited)
        }
    }

    /** Where the conversation's sheet was opened from, while it is open. */
    var sheet by mutableStateOf<SheetFrom?>(null)

    /** Asks the composer's field for focus, as choosing "Commands" does; counts requests. */
    var focusRequests by mutableIntStateOf(0)
        private set

    fun focusField() {
        focusRequests++
    }

    /** How many photos are being made ready to send, and why the last photo or file couldn't be. */
    var preparing by mutableIntStateOf(0)
        private set
    var attachError by mutableStateOf<String?>(null)
        private set

    /**
     * Adds the photos at [uris] to the draft, each scaled and encoded to
     * send, in order, as many as fit in one message of at most [limit]. Where
     * only one fits, a new one takes the place of the one there. [done] runs
     * for each once it has been read, as to delete a photo the camera wrote.
     */
    fun attach(context: Context, uris: List<Uri>, limit: Int, done: (Uri) -> Unit = {}) {
        if (uris.isEmpty()) return
        val app = context.applicationContext
        attachError = null
        // Held as being made ready until the kept draft is back, which a photo
        // from a camera that outlived the app can arrive before.
        preparing += uris.size
        viewModelScope.launch {
            snapshotFlow { restored }.first { it }
            val replacing = limit == 1
            val room = if (replacing) 1 else (limit - images.size - (preparing - uris.size)).coerceAtLeast(0)
            val taken = uris.take(room)
            preparing -= uris.size - taken.size
            uris.drop(room).forEach(done)
            if (taken.size < uris.size) attachError = photoLimitNote(limit)
            // One at a time: each decodes a photo of up to 24 MB.
            for (uri in taken) {
                try {
                    val image = prepareImage(app, uri)
                    images = if (replacing) listOf(image) else images + image
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    attachError = "Couldn’t prepare this image. Try a smaller photo."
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
        attachError = null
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
    fun attachFiles(context: Context, uris: List<Uri>, photoLimit: Int, left: (List<Uri>) -> Unit = {}) {
        if (uris.isEmpty()) return
        val app = context.applicationContext
        attachError = null
        preparingFiles += uris.size
        viewModelScope.launch {
            var waiting = uris.size
            try {
                snapshotFlow { restored }.first { it }
                addingFiles.withLock {
                    for (uri in uris) {
                        attachFile(app, uri, photoLimit)?.let { attachError = it }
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
    private suspend fun attachFile(app: Context, uri: Uri, photoLimit: Int): String? {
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
            val file = vm.drafts.take(name, room) {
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

    /** Whether the draft is to show although a decision waits, since something was just added to it. */
    var showDraft by mutableStateOf(false)

    /**
     * Adds what other apps shared for this chat to the draft: the words after
     * any there, and the files as [attachFiles] does. A message on its way
     * goes first, as it was, so what is added isn't taken for part of it.
     * Until it is added it waits, also for the chat to show again.
     */
    fun addShared(context: Context, photoLimit: Int) {
        viewModelScope.launch {
            snapshotFlow { restored && !sending }.first { it }
            vm.takeShared(session).forEach {
                add(context, it, photoLimit)
                showDraft = true
            }
        }
    }

    private fun add(context: Context, shared: Shared, photoLimit: Int) {
        if (shared.text.isNotEmpty()) {
            val all = listOf(text.trimEnd(), shared.text).filter(String::isNotEmpty).joinToString("\n\n")
            input = TextFieldValue(all, TextRange(all.length))
        }
        keep()
        attachFiles(context, shared.files.map(Uri::parse), photoLimit) { rest ->
            vm.keepShared(session, Shared(files = rest.map(Uri::toString)))
        }
    }

    /** Takes [file] off the draft. */
    fun remove(file: DraftFile) {
        files = files.filterNot { it.id == file.id }
        attachError = null
    }

    /** Forgets why the last photo or file couldn't be added. */
    fun dismissAttachError() {
        attachError = null
    }

    /** A message that may have been sent before, by its key, which the person asked to send in [mode]. */
    class Doubt(val key: String, val mode: SendMode)

    /** What the person has yet to decide on sending again. */
    var doubt by mutableStateOf<Doubt?>(null)
        private set

    fun dontSendAgain() {
        doubt = null
    }

    /** Sends what [doubt] is about, which the person chose knowing that it may arrive twice. */
    fun sendAgain(done: (Boolean) -> Unit) {
        val doubt = doubt ?: return
        this.doubt = null
        send(doubt.mode, again = doubt.key, done)
    }

    /**
     * Sends the draft in [mode]; [done] says whether the computer has it.
     * The computer decides, as the desktop does, whether it runs a command.
     * One that may have been sent before becomes a [doubt] instead, unless
     * the person chose to send it [again], by its key.
     */
    fun send(mode: SendMode, again: String? = null, done: (Boolean) -> Unit) {
        val draft = this.draft
        if (!vm.outgoing.begin(session, draft)) return done(false)
        // It was about what goes with this message, which the person sends without it.
        attachError = null
        val ended = { how: Sending ->
            val delivered = how == Sending.Delivered
            if (how is Sending.Doubted) doubt = Doubt(how.key, mode)
            // Also once this screen has gone: the draft kept as it went is forgotten.
            if (delivered) keeper.delivered(draft)
            vm.outgoing.ended(session, delivered)
            done(delivered)
        }
        // Written before it goes, to send again from should the app end meanwhile.
        keep()
        val progress = { filesSent: Float? -> vm.outgoing.progress(session, filesSent) }
        vm.outgoing.stoppedBy(session, vm.send(computer, session, draft, mode, again, progress, told = { tellsOfDraft && this.draft == draft }, ended))
    }

    /** Stops sending while the files are still on their way, before the message goes; the draft stays. */
    fun cancelSending() = vm.stopSending(session)

    /** Takes [sent], which the computer has, off the draft. What was written or added since stays for the next message. */
    private fun takeOff(sent: Draft) {
        if (text == sent.text) input = TextFieldValue()
        // Each once: the same photo may have been added again since.
        images = sent.images.fold(images) { left, image -> left - image }
        files = files - sent.files.toSet()
        // Now, so neither an earlier pause's write nor one due lingers as the draft.
        keep()
    }

    private fun cleared() {
        input = TextFieldValue()
        images = emptyList()
        files = emptyList()
        keep()
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(draft)

    override fun onCleared() {
        keep()
        vm.outgoing.closed(session, delivered)
        vm.openDrafts -= keeping
        vm.closeConversation(session)
    }
}

/** Why a photo was left out: only [limit] go with one message. */
internal fun photoLimitNote(limit: Int): String =
    if (limit == 1) "One photo goes with a message here." else "Up to $limit photos go with one message."
