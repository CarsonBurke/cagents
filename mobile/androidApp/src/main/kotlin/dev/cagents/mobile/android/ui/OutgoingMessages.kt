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
 * A conversation that goes on as another session meanwhile, as when it moves
 * to another account, takes its message along: either session's screens show
 * it. Call it from the main thread.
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

    /** Sessions that went on as another: from the old one to the new. */
    private val went = mutableStateMapOf<String, String>()

    /** The session [session]'s conversation goes by now. */
    private fun now(session: String): String = generateSequence(session) { went[it] }.last()

    /** The conversation of [from] goes on as [to], with the message on its way to it and the screens that show it. */
    fun moved(from: String, to: String) {
        if (from == to || (from in messages && to in messages)) return
        // One that is back under an earlier id is there, so following never leads round in a circle.
        went -= to
        went[from] = to
        messages.remove(from)?.let { messages[to] = it }
        screens.remove(from)?.let { screens[to] = screens[to].orEmpty() + it }
        gone.remove(from)?.let { if (to !in screens) gone[to] = it }
    }

    /** A screen of [session] opened; [takeOff] takes a draft the computer has off what it shows. */
    fun opened(session: String, takeOff: (Draft) -> Unit) {
        val now = now(session)
        gone -= now
        screens[now] = screens[now].orEmpty() + takeOff
    }

    fun closed(session: String, takeOff: (Draft) -> Unit) {
        val now = now(session)
        val left = screens[now].orEmpty() - takeOff
        if (left.isNotEmpty()) {
            screens[now] = left
            return
        }
        screens -= now
        if (now in messages) gone[now] = takeOff
    }

    fun sending(session: String): Boolean = now(session) in messages

    /** How much of its files the computer has, from 0 to 1, while they go ahead of the message. */
    fun filesSent(session: String): Float? = messages[now(session)]?.filesSent

    /** [draft] is on its way to [session], unless another message is: one goes at a time. */
    fun begin(session: String, draft: Draft): Boolean {
        val now = now(session)
        if (now in messages) return false
        messages[now] = Message(draft)
        return true
    }

    fun progress(session: String, filesSent: Float?) {
        messages[now(session)]?.filesSent = filesSent
    }

    /** What [cancel] stops, unless sending has ended already. */
    fun stoppedBy(session: String, job: Job) {
        messages[now(session)]?.job = job
    }

    /** Stops sending while the files are still on their way, before the message goes; whether it did. */
    fun cancel(session: String): Boolean {
        val job = messages[now(session)]?.takeIf { it.filesSent != null }?.job ?: return false
        job.cancel()
        return true
    }

    /** The message to [session] was [delivered] or not. Its draft goes before Send comes back. */
    fun ended(session: String, delivered: Boolean) {
        val now = now(session)
        val message = messages[now] ?: return
        val last = gone.remove(now)
        if (delivered) (screens[now] ?: listOfNotNull(last)).forEach { it(message.draft) }
        messages -= now
    }
}
