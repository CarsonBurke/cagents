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
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.SendMode
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch

/**
 * Follows one conversation from when its screen opens until it leaves the
 * back stack, and holds what the person is writing to it: its words and the
 * photos going with them. That draft is kept on the phone, so it is there
 * again after leaving the conversation or Android ending the app.
 */
internal class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel() {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text

    /** The photos going with the next message, in the order they were added. */
    var images by mutableStateOf<List<ImageAttachment>>(emptyList())
        private set
    var sending by mutableStateOf(false)
        private set

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** How it goes on once it ran out of usage. */
    val limitWaits = vm.limitWaits(session)

    /** For the computer it was opened on, even if the phone is set up for another meanwhile. */
    private val keeper = DraftKeeper(vm.drafts, vm.settings.value.computer, session, viewModelScope)

    private val keeping: Pair<String, () -> Unit> = session to ::keep

    init {
        vm.openConversation(session)
        vm.openDrafts += keeping
        // Sent from a screen of this conversation gone since: no longer a draft here either.
        viewModelScope.launch {
            keeper.deliveries.collect { sent -> if (Draft(text, images) == sent) cleared() }
        }
        viewModelScope.launch {
            val kept = keeper.restore()
            if (text.isEmpty()) input = TextFieldValue(kept.text, TextRange(kept.text.length))
            if (images.isEmpty()) images = kept.images
            restored = true
            snapshotFlow { Draft(text, images) }.collect(keeper::edited)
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

    /** How many photos are being made ready to send, and why the last one couldn't be. */
    var preparing by mutableIntStateOf(0)
        private set
    var imageError by mutableStateOf<String?>(null)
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
        imageError = null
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
            if (taken.size < uris.size) imageError = photoLimitNote(limit)
            // One at a time: each decodes a photo of up to 24 MB.
            for (uri in taken) {
                try {
                    val image = prepareImage(app, uri)
                    images = if (replacing) listOf(image) else images + image
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    imageError = "Couldn’t prepare this image. Try a smaller photo."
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
        imageError = null
    }

    /** Forgets why the last photo couldn't be added. */
    fun dismissImageError() {
        imageError = null
    }

    /**
     * Sends the draft in [mode]; [done] says whether the computer took it.
     * The computer decides, as the desktop does, whether it runs a command.
     */
    fun send(mode: SendMode, done: (Boolean) -> Unit) {
        val draft = Draft(this.text, images)
        sending = true
        val sent = { delivered: Boolean ->
            sending = false
            if (delivered) {
                // Also once this screen has gone: the draft kept as it went is forgotten.
                keeper.delivered(draft)
                if (this.text == draft.text) input = TextFieldValue()
                // Photos added while it was sending stay for the next message.
                images = images.filterNot { image -> draft.images.any { it === image } }
                // Now, so neither an earlier pause's write nor one due lingers as the draft.
                keep()
            }
            done(delivered)
        }
        vm.send(session, draft.text.trim(), mode, draft.images, sent)
    }

    private fun cleared() {
        input = TextFieldValue()
        images = emptyList()
        keep()
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(Draft(text, images))

    override fun onCleared() {
        keep()
        vm.openDrafts -= keeping
        vm.closeConversation(session)
    }
}

/** Why a photo was left out: only [limit] go with one message. */
internal fun photoLimitNote(limit: Int): String =
    if (limit == 1) "One photo goes with a message here." else "Up to $limit photos go with one message."
