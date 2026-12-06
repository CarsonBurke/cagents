package dev.cagents.mobile.android.data

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.launch
import kotlin.time.Duration
import kotlin.time.Duration.Companion.milliseconds

/**
 * When one conversation's draft is written to [drafts]: once typing pauses
 * for [pause], at once when the screen goes or the app is put away, and
 * forgotten once it is delivered. A draft being sent stays kept until the
 * computer has it, so a send lost on the way, even with the app, loses
 * nothing; delivery forgets it only if nothing newer was written since.
 * Call it from one thread, the main one; the pause runs on [scope].
 */
class DraftKeeper(
    private val drafts: Drafts,
    private val computer: String,
    private val session: String,
    private val scope: CoroutineScope,
    private val pause: Duration = 400.milliseconds,
    /** Where it hears of deliveries for as long as the screen lasts. */
    listening: CoroutineScope = scope,
) {
    /** What was last written, once the draft kept before has been read back; null until then. */
    private var written: Draft? = null
    private var pending: Job? = null

    /** The last draft of this conversation the computer had, sent from here or from a screen gone since. */
    private var lastDelivered: Draft? = null
    private val heard = MutableSharedFlow<Draft>(extraBufferCapacity = 16)

    /**
     * Drafts of this conversation the computer has had since this screen
     * opened, wherever they were sent from: one still shown here was sent,
     * not kept.
     */
    val deliveries: SharedFlow<Draft> get() = heard

    init {
        listening.launch(start = CoroutineStart.UNDISPATCHED) {
            drafts.deliveries.collect { (to, of, sent) ->
                if (to != computer || of != session) return@collect
                lastDelivered = sent
                if (written == sent) written = Draft()
                heard.emit(sent)
            }
        }
    }

    /**
     * The draft kept before, unless it has been sent meanwhile. Nothing is
     * written until it has been read, so it isn't lost to what is typed
     * meanwhile.
     */
    suspend fun restore(): Draft {
        val kept = drafts.load(computer, session) ?: Draft()
        // Sent from a screen gone since, whose delivery forgets it on disk too.
        return (if (kept == lastDelivered) Draft() else kept).also { written = it }
    }

    /** The draft as it is now; written once typing pauses. */
    fun edited(draft: Draft) {
        pending?.cancel()
        pending = scope.launch {
            delay(pause)
            write(draft)
        }
    }

    /** Writes the draft now, as the screen goes or the app is put away. */
    fun keep(draft: Draft) {
        pending?.cancel()
        write(draft)
    }

    /** The computer has [sent]: it is no longer a draft, unless the person has written something else since. */
    fun delivered(sent: Draft) {
        lastDelivered = sent
        if (written == sent) written = Draft()
        drafts.delivered(computer, session, sent)
    }

    private fun write(draft: Draft) {
        if (written == null || draft == written) return
        written = draft
        drafts.save(computer, session, draft)
    }
}
