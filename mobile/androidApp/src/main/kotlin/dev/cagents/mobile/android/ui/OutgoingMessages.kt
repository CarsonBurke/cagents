package dev.cagents.mobile.android.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import dev.cagents.mobile.android.data.Draft
import kotlinx.coroutines.Job

/**
 * The message on its way to each conversation, for as long as sending it
 * takes, which can be longer than the screen it was sent from lasts: a
 * screen opened meanwhile shows it, can stop it, and can't send it again.
 * Call it from the main thread.
 */
internal class OutgoingMessages {
    private class Message(val draft: Draft) {
        var filesSent by mutableStateOf<Float?>(null)
        var job: Job? = null
    }

    private val messages = mutableStateMapOf<String, Message>()

    /** What takes a delivered draft off each open screen of a conversation. */
    private val screens = mutableMapOf<String, List<(Draft) -> Unit>>()

    /** The same for the last screen to go while a message was on its way, whose draft is the one kept. */
    private val gone = mutableMapOf<String, (Draft) -> Unit>()

    /** A screen of [session] opened; [takeOff] takes a draft the computer has off what it shows. */
    fun opened(session: String, takeOff: (Draft) -> Unit) {
        gone -= session
        screens[session] = screens[session].orEmpty() + takeOff
    }

    fun closed(session: String, takeOff: (Draft) -> Unit) {
        val left = screens[session].orEmpty() - takeOff
        if (left.isNotEmpty()) {
            screens[session] = left
            return
        }
        screens -= session
        if (session in messages) gone[session] = takeOff
    }

    fun sending(session: String): Boolean = session in messages

    /** How much of its files the computer has, from 0 to 1, while they go ahead of the message. */
    fun filesSent(session: String): Float? = messages[session]?.filesSent

    /** [draft] is on its way to [session], unless another message is: one goes at a time. */
    fun begin(session: String, draft: Draft): Boolean {
        if (session in messages) return false
        messages[session] = Message(draft)
        return true
    }

    fun progress(session: String, filesSent: Float?) {
        messages[session]?.filesSent = filesSent
    }

    /** What [cancel] stops, unless sending has ended already. */
    fun stoppedBy(session: String, job: Job) {
        messages[session]?.job = job
    }

    /** Stops sending while the files are still on their way, before the message goes. */
    fun cancel(session: String) {
        messages[session]?.takeIf { it.filesSent != null }?.job?.cancel()
    }

    /** The message to [session] was [delivered] or not. Its draft goes before Send comes back. */
    fun ended(session: String, delivered: Boolean) {
        val message = messages[session] ?: return
        val last = gone.remove(session)
        if (delivered) (screens[session] ?: listOfNotNull(last)).forEach { it(message.draft) }
        messages -= session
    }
}
